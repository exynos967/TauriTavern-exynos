use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::json;

use crate::repositories::{
    SqliteAgentProfileRepository, SqliteAgentRepository, SqliteCharacterRepository,
    SqliteWorldInfoRepository,
};
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_domain::errors::DomainError;
use tt_domain::models::agent::plan::{AgentPlanMode, AgentPlanPolicy};
use tt_domain::models::agent::profile::{
    AGENT_PROFILE_KIND, AGENT_PROFILE_SCHEMA_VERSION, AgentContextPolicy, AgentDelegationPolicy,
    AgentModelBinding, AgentModelBindingMode, AgentOutputArtifact, AgentOutputArtifactTarget,
    AgentOutputPolicy, AgentPresetBinding, AgentPresetBindingMode, AgentProfileDefinition,
    AgentProfileId, AgentProfileInstructions, AgentProfileSourceTrace, AgentRunPolicy,
    AgentSkillPolicy, AgentToolPolicy, AgentWorkspacePolicy, ResolvedAgentOutputPolicy,
    ResolvedAgentProfile,
};
use tt_domain::models::agent::session::{AgentSession, NewAgentSessionMessage};
use tt_domain::models::agent::{
    AgentChatRef, AgentChatRunTarget, AgentModelContentPart, AgentModelMessage, AgentModelRole,
    AgentRun, AgentRunEventLevel, AgentRunPresentation, AgentRunStatus, AgentRunTarget,
    ArtifactSpec, ArtifactTarget, CommitPolicy, WorkspaceInputManifest, WorkspaceManifest,
    WorkspacePath, WorkspaceRootCommit, WorkspaceRootLifecycle, WorkspaceRootMount,
    WorkspaceRootScope, WorkspaceRootSpec,
};
use tt_ports::avatar_images::{AvatarImageProcessor, ImageCrop};
use tt_ports::repositories::agent_profile_repository::{
    AgentProfileRepository, AgentProfileStorageIssueKind, AgentProfileStorageRepairAction,
};
use tt_ports::repositories::agent_run_repository::{
    AgentRunEventReadQuery, AgentRunListQuery, AgentRunRepository,
};
use tt_ports::repositories::agent_session_repository::{
    AgentSessionMessageReadQuery, AgentSessionRepository,
};
use tt_ports::repositories::agent_workspace_lifecycle_repository::{
    AgentPersistentStatePruneRequest, AgentWorkspaceLifecycleRepository,
};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::workspace_repository::WorkspaceRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;
use tt_ports::workspace_fs::WorkspaceWriteGuard;

struct PassThroughAvatarProcessor;

#[async_trait]
impl AvatarImageProcessor for PassThroughAvatarProcessor {
    async fn process(
        &self,
        bytes: Vec<u8>,
        _crop: Option<ImageCrop>,
    ) -> Result<Vec<u8>, DomainError> {
        Ok(bytes)
    }
}

fn open_test_library(root: &std::path::Path) -> Arc<SqliteLibrary> {
    SqliteLibrary::open(root).expect("open test sqlite library")
}

#[tokio::test]
async fn sqlite_world_info_preserves_bytes_and_lists_sorted_entries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = open_test_library(temp.path());
    let repo = SqliteWorldInfoRepository::new(lib, Arc::default(), 4 * 1024 * 1024);

    // Lossless preservation including lone surrogate escape, >2^53 int, extensions, and key order.
    let raw_lore = br#"{"entries":{"0":{"uid":0,"comment":"Dragon Cave","key":["dragon","wyrm"],"content":"\ud800 ancient fire","order":9007199254740993}},"name":"Display","extensions":{"z": 1, "a": 2}}"#;
    repo.write_world_info_json("Lore", raw_lore.to_vec())
        .await
        .expect("write Lore");
    repo.write_world_info_json(
        "Lore - 2",
        br#"{"entries":{},"name":"","extensions":42}"#.to_vec(),
    )
    .await
    .expect("write Lore - 2");
    repo.write_world_info_json(
        " Lore",
        br#"{"entries":{"0":{"uid":0,"content":"leading"}}}"#.to_vec(),
    )
    .await
    .expect("write leading space");

    assert_eq!(
        repo.read_world_info_json("Lore")
            .await
            .expect("read Lore")
            .as_deref(),
        Some(raw_lore.as_slice())
    );
    assert_eq!(
        repo.read_world_info_json(" Lore")
            .await
            .expect("read spaced")
            .as_deref(),
        Some(br#"{"entries":{"0":{"uid":0,"content":"leading"}}}"#.as_slice())
    );

    // `Lore - 2.json` sorts before `Lore.json` under SillyTavern ICU file-name order.
    let list = repo.list_world_info().await.expect("list world info");
    let ids: Vec<&str> = list.iter().map(|i| i.file_id.as_str()).collect();
    assert_eq!(ids, vec![" Lore", "Lore - 2", "Lore"]);
    assert_eq!(list[2].name, "Display");
    assert_eq!(list[2].extensions.get(), r#"{"z": 1, "a": 2}"#);

    // Commit session round-trip.
    let commit = repo.begin_commit().await.expect("begin commit");
    let body = br#"{"name":"Committed","data":{"entries":{"1":{"uid":1,"comment":"Alchemy","key":["potion"],"content":"brewing elixir"}}}}"#;
    let next = repo
        .append_commit(&commit.session_id, 0, body)
        .await
        .expect("append commit");
    assert_eq!(next, body.len() as u64);
    repo.finish_commit(&commit.session_id, body.len() as u64)
        .await
        .expect("finish commit");

    assert_eq!(
        repo.read_world_info_json("Committed")
            .await
            .expect("read committed")
            .as_deref(),
        Some(br#"{"entries":{"1":{"uid":1,"comment":"Alchemy","key":["potion"],"content":"brewing elixir"}}}"#.as_slice())
    );

    repo.delete_world_info("Lore").await.expect("delete Lore");
    assert!(
        repo.read_world_info_json("Lore")
            .await
            .expect("read deleted")
            .is_none()
    );
    assert!(
        repo.read_world_info_json(" Lore")
            .await
            .expect("read spaced still exists")
            .is_some()
    );
}

#[tokio::test]
async fn sqlite_character_repository_aggregates_sql_chats_and_handles_rename_delete() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = open_test_library(temp.path());
    let chars_dir = temp.path().join("default-user/characters");
    let repo = SqliteCharacterRepository::new(
        Arc::clone(&lib),
        chars_dir.clone(),
        temp.path().join("default-user/user/images"),
        temp.path().join("missing-default.png"),
        Arc::new(PassThroughAvatarProcessor),
    );

    let card_json = serde_json::to_string(&json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": "Alice",
        "data": {
            "name": "Alice",
            "description": "Curious explorer",
            "first_mes": "Hello!"
        }
    }))
    .expect("card json");

    let created = repo
        .create_with_avatar("Alice", &card_json, None, None)
        .await
        .expect("create character");
    assert_eq!(created.character_id, "Alice");

    // Seed a chat row directly in SQLite for Alice and verify SQL aggregation works with zero ChatRepository coupling.
    lib.write_async(|conn| {
        conn.execute(
            "INSERT INTO chats (
                kind, owner_key, file_name, header_raw, message_count,
                last_message_preview, last_message_full, last_message_date,
                last_message_epoch_ms, byte_size, revision, created_at_ms, updated_at_ms
             ) VALUES ('character', 'Alice', 'chat_1', '{}', 5, 'preview', 'Full last line', '2026-01-01', 1700000000000, 2048, 1, 1700000000000, 1700000000000)",
            [],
        )
        .expect("insert test chat");
        Ok(())
    })
    .await
    .expect("seed chat");

    let chats = repo
        .get_character_chats("Alice", false)
        .await
        .expect("get chats");
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].file_name, "chat_1.jsonl");
    assert_eq!(chats[0].file_size, "2.00kb");
    assert_eq!(chats[0].chat_items, 5);
    assert_eq!(chats[0].last_message, "Full last line");

    // Mark row with a sentinel timestamp so we prove `find_all()` serves directly
    // from `shallow_json` without re-parsing the PNG or rewriting the `characters` row.
    lib.write_async(|conn| {
        conn.execute(
            "UPDATE characters SET updated_at_ms = 42 WHERE avatar = 'Alice.png'",
            [],
        )
        .expect("set sentinel updated_at_ms");
        Ok(())
    })
    .await
    .expect("update sentinel");

    let shallow_list = repo.find_all().await.expect("find all shallow");
    assert_eq!(shallow_list.len(), 1);
    assert_eq!(shallow_list[0].chat_size, 2048);
    assert_eq!(shallow_list[0].date_last_chat, 1_700_000_000_000);

    let updated_at: i64 = lib
        .read_async(|conn| {
            Ok(conn
                .query_row(
                    "SELECT updated_at_ms FROM characters WHERE avatar = 'Alice.png'",
                    [],
                    |r| r.get(0),
                )
                .expect("read updated_at_ms"))
        })
        .await
        .expect("read sentinel");
    assert_eq!(
        updated_at, 42,
        "find_all() must hit SQLite shallow_json without rewriting characters"
    );

    // Verify disk PNG is a pure avatar (no chara/ccv3 chunks) and export round-trips metadata.
    let disk_png = std::fs::read(chars_dir.join("Alice.png")).expect("read Alice avatar png");
    assert!(
        crate::png_card_metadata::read_character_data_from_png(&disk_png).is_err(),
        "stored character disk PNG must be pure avatar without chara/ccv3 metadata"
    );
    let stored_json = repo
        .read_character_card_json("Alice")
        .await
        .expect("read stored card json");
    let exported_png = repo
        .export_character_png_bytes("Alice", &stored_json)
        .await
        .expect("export png bytes");
    let round_tripped = crate::png_card_metadata::read_character_data_from_png(&exported_png)
        .expect("read exported character png metadata");
    let round_tripped_val: serde_json::Value =
        serde_json::from_str(&round_tripped).expect("parse round-tripped json");
    assert_eq!(round_tripped_val["spec"], "chara_card_v3");
    assert_eq!(round_tripped_val["name"], "Alice");
    assert_eq!(round_tripped_val["data"]["description"], "Curious explorer");
    assert_eq!(round_tripped_val["data"]["first_mes"], "Hello!");

    // Rename moves chats to new owner_key atomically.
    let renamed = repo.rename("Alice", "Bob").await.expect("rename");
    assert_eq!(renamed, "Bob");
    let reloaded_bob = repo.find_by_name("Bob").await.expect("load Bob").character;
    assert_eq!(reloaded_bob.chat_size, 2048);
    assert!(
        repo.get_character_chats("Alice", false)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        repo.get_character_chats("Bob", false).await.unwrap().len(),
        1
    );

    // Duplicate & delete with cascade chats.
    let dup = repo.duplicate("Bob").await.expect("duplicate");
    assert_eq!(dup, "Bob_1");
    repo.delete("Bob", true).await.expect("delete with chats");
    assert!(
        repo.get_character_chats("Bob", false)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn sqlite_character_rename_recovers_failed_old_avatar_delete_via_outbox() {
    use crate::repositories::character_avatar_outbox::test_hooks::ScopedAvatarPublishFailure;

    let temp = tempfile::tempdir().expect("tempdir");
    let lib = open_test_library(temp.path());
    let chars_dir = temp.path().join("default-user").join("characters");
    let repo = SqliteCharacterRepository::new(
        Arc::clone(&lib),
        chars_dir.clone(),
        temp.path().join("default-user").join("user").join("images"),
        temp.path().join("default-user").join("default_avatar.png"),
        Arc::new(PassThroughAvatarProcessor),
    );

    let alpha_card = serde_json::to_string(&json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": "Alpha",
        "data": { "name": "Alpha" }
    }))
    .unwrap();
    repo.create_with_avatar("Alpha", &alpha_card, None, None)
        .await
        .expect("create Alpha");
    let old_png = chars_dir.join("Alpha.png");
    assert!(old_png.is_file());

    // Block deletion of `Alpha.png` via Outbox publish failure hook: SQLite commit point
    // succeeds with both `Beta.png` write and `Alpha.png` delete durably queued in Outbox.
    // `Beta.png` is published and cleared, while `Alpha.png` delete remains queued for recovery.
    let fail_old = ScopedAvatarPublishFailure::persistent(
        old_png.clone(),
        "simulated locked old avatar delete failure",
    );

    let err = repo
        .rename("Alpha", "Beta")
        .await
        .expect_err("rename with blocked old PNG delete MUST surface publish failure");
    assert!(err.to_string().contains("Alpha.png"), "{err}");
    assert!(
        chars_dir.join("Beta.png").is_file(),
        "new Beta.png avatar is published"
    );
    assert!(
        old_png.is_file(),
        "blocked old Alpha.png remains until recovery"
    );

    // Once the filesystem lock clears, restarting / next operation reconciles the pending delete.
    drop(fail_old);
    let restarted = SqliteCharacterRepository::new(
        Arc::clone(&lib),
        chars_dir.clone(),
        temp.path().join("default-user").join("user").join("images"),
        temp.path().join("default-user").join("default_avatar.png"),
        Arc::new(PassThroughAvatarProcessor),
    );
    let loaded = restarted
        .find_by_name("Beta")
        .await
        .expect("Beta is readable and triggers restart outbox reconciliation")
        .character;
    assert_eq!(loaded.avatar, "Beta.png");
    assert!(
        !old_png.exists(),
        "pending old Alpha.png delete must complete on recovery"
    );
    assert!(chars_dir.join("Beta.png").is_file());
}

#[tokio::test]
async fn sqlite_character_rename_avoids_retained_chat_collision_and_rolls_back_png_on_sql_failure()
{
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = open_test_library(temp.path());
    let chars_dir = temp.path().join("default-user").join("characters");
    let repo = SqliteCharacterRepository::new(
        Arc::clone(&lib),
        chars_dir.clone(),
        temp.path().join("default-user/user/images"),
        temp.path().join("missing-default.png"),
        Arc::new(PassThroughAvatarProcessor),
    );

    let alice_card = serde_json::to_string(&json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": "Alice",
        "data": { "name": "Alice" }
    }))
    .unwrap();
    let bob_card = serde_json::to_string(&json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": "Bob",
        "data": { "name": "Bob" }
    }))
    .unwrap();
    repo.create_with_avatar("Alice", &alice_card, None, None)
        .await
        .expect("create Alice");
    repo.create_with_avatar("Bob", &bob_card, None, None)
        .await
        .expect("create Bob");

    // Seed chats + chat_store_kv for both Alice and Bob.
    lib.write_async(|conn| {
        conn.execute(
            "INSERT INTO chats (kind, owner_key, file_name, header_raw, integrity, message_count, byte_size, last_message_preview, last_message_full, last_message_date, last_message_epoch_ms, revision, created_at_ms, updated_at_ms)
             VALUES
               ('character', 'Alice', 'alice_chat', '{}', 'integ-a', 1, 100, 'a', 'a', '2026-01-01', 1000, 1, 1000, 1000),
               ('character', 'Bob', 'bob_chat', '{}', 'integ-b', 1, 200, 'b', 'b', '2026-01-02', 2000, 1, 2000, 2000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chat_store_kv (scope_kind, owner_key, owner_identity, namespace, entry_key, raw_json, updated_at_ms)
             VALUES
               ('character', 'Alice', 'integ-a', 'ext', 'k', '{\"owner\":\"alice\"}', 1000),
               ('character', 'Bob', 'integ-b', 'ext', 'k', '{\"owner\":\"bob\"}', 2000)",
            [],
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();

    // 1. Delete Bob with `delete_chats = false` so `Bob.png` is gone while Bob's chats are retained.
    repo.delete("Bob", false)
        .await
        .expect("delete Bob keeping chats");
    assert!(!chars_dir.join("Bob.png").exists());

    // 2. Rename Alice -> Bob must detect Bob's retained chats and allocate a safe unique stem `Bob1`
    //    instead of silently skipping Alice's chat migration or hijacking Bob's retained chats.
    let renamed = repo
        .rename("Alice", "Bob")
        .await
        .expect("rename avoiding retained chat collision");
    assert_eq!(renamed, "Bob1");
    assert!(!chars_dir.join("Alice.png").exists());
    assert!(chars_dir.join("Bob1.png").is_file());
    assert_eq!(
        repo.get_character_chats("Alice", false)
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        repo.get_character_chats("Bob1", false).await.unwrap().len(),
        1
    );
    assert_eq!(
        repo.get_character_chats("Bob", false).await.unwrap().len(),
        1
    );

    let (bob1_kv, bob_kv): (String, String) = lib
        .read_async(|conn| {
            let a = conn
                .query_row(
                    "SELECT raw_json FROM chat_store_kv WHERE scope_kind = 'character' AND owner_key = 'Bob1' AND owner_identity = 'integ-a'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let b = conn
                .query_row(
                    "SELECT raw_json FROM chat_store_kv WHERE scope_kind = 'character' AND owner_key = 'Bob' AND owner_identity = 'integ-b'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            Ok((a, b))
        })
        .await
        .unwrap();
    assert_eq!(bob1_kv, r#"{"owner":"alice"}"#);
    assert_eq!(bob_kv, r#"{"owner":"bob"}"#);

    // 3. Simulated SQL failure during rename must roll back the new PNG and keep the source PNG byte-for-byte intact.
    let before_bytes = std::fs::read(chars_dir.join("Bob1.png")).unwrap();
    lib.write_async(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER abort_chat_rename BEFORE UPDATE ON chats
             BEGIN
                 SELECT RAISE(ABORT, 'injected sql rename failure');
             END;",
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();

    let err = repo
        .rename("Bob1", "Charlie")
        .await
        .expect_err("injected SQL error must fail rename");
    assert!(err.to_string().contains("injected sql rename failure"));

    assert_eq!(
        std::fs::read(chars_dir.join("Bob1.png")).unwrap(),
        before_bytes,
        "source PNG must remain byte-for-byte intact after SQL failure"
    );
    assert!(
        !chars_dir.join("Charlie.png").exists(),
        "new target PNG must be rolled back on SQL failure"
    );
    assert_eq!(
        repo.get_character_chats("Bob1", false).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn sqlite_agent_profile_scans_issues_and_repairs_identity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = open_test_library(temp.path());
    let repo = SqliteAgentProfileRepository::new(Arc::clone(&lib));

    let profile = sample_profile("writer");
    repo.save_profile(&profile).await.expect("save profile");

    let mut mismatched = sample_profile("other");
    mismatched.schema_version = 99;
    mismatched.kind = "wrong.kind".to_string();
    let mismatched_json = serde_json::to_string_pretty(&mismatched).unwrap();
    lib.write_async(move |conn| {
        conn.execute(
            "INSERT INTO agent_profiles (id, raw_json, updated_at_ms) VALUES (?1, ?2, 1)",
            params!["broken-json", "{"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_profiles (id, raw_json, updated_at_ms) VALUES (?1, ?2, 1)",
            params!["mismatched", mismatched_json],
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();

    let scan = repo.scan_profiles().await.expect("scan");
    assert_eq!(scan.profiles.len(), 1);
    assert_eq!(scan.issues.len(), 2);
    assert_eq!(
        scan.issues[0].kind,
        AgentProfileStorageIssueKind::InvalidJson
    );
    assert_eq!(
        scan.issues[1].recommended_action,
        Some(AgentProfileStorageRepairAction::NormalizeIdentity)
    );

    let mismatched_id = AgentProfileId::parse("mismatched").unwrap();
    repo.normalize_profile_file_identity(&mismatched_id)
        .await
        .expect("repair identity");
    let repaired = repo
        .load_profile(&mismatched_id)
        .await
        .expect("load repaired")
        .expect("exists");
    assert_eq!(repaired.id.as_str(), "mismatched");
    assert_eq!(repaired.schema_version, AGENT_PROFILE_SCHEMA_VERSION);
    assert_eq!(repaired.kind, AGENT_PROFILE_KIND);
}

#[tokio::test]
async fn sqlite_agent_repository_handles_sessions_runs_events_and_persistent_workspaces() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = open_test_library(temp.path());
    let ws_root = temp.path().join("_tauritavern/agent-workspaces");
    let repo = SqliteAgentRepository::new(lib, ws_root);

    // 1. Session + message history pagination.
    let session = AgentSession {
        id: "sess_1".to_string(),
        title: None,
        created_at: Utc::now(),
        last_used_at: None,
        forked_from: None,
    };
    repo.create_session(&session, None)
        .await
        .expect("create session");
    let sess_run = AgentRun {
        id: "run_sess_1".to_string(),
        workspace_id: "sess_1".to_string(),
        target: AgentRunTarget::Session {
            session_id: "sess_1".to_string(),
        },
        profile_id: None,
        status: AgentRunStatus::Created,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    repo.create_run(&sess_run)
        .await
        .expect("create session run");
    for i in 0..3 {
        repo.append_session_message(
            "sess_1",
            None,
            NewAgentSessionMessage {
                run_id: "run_sess_1".to_string(),
                message: AgentModelMessage {
                    role: AgentModelRole::User,
                    parts: vec![AgentModelContentPart::Text {
                        text: format!("msg {i}"),
                    }],
                    provider_metadata: serde_json::Value::Null,
                },
                origin: None,
                compaction: None,
            },
        )
        .await
        .expect("append session msg");
    }
    let page = repo
        .read_session_page(
            "sess_1",
            AgentSessionMessageReadQuery {
                before_seq: Some(3),
                limit: 2,
            },
        )
        .await
        .expect("read session page");
    assert_eq!(page.last_seq, 3);
    assert_eq!(page.messages.len(), 2);
    assert_eq!(page.messages[0].seq, 1);
    assert_eq!(page.messages[1].seq, 2);

    // 2. Chat run + events + checkpoint + persistent workspace commit/copy/prune/slim.
    let chat_run = AgentRun {
        id: "run_chat_1".to_string(),
        workspace_id: "ws_chat_1".to_string(),
        target: AgentRunTarget::Chat(AgentChatRunTarget {
            chat_ref: AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name: "chat_1.jsonl".to_string(),
            },
            stable_chat_id: "stable_1".to_string(),
            generation_type: "normal".to_string(),
            skill_scope_refs: Default::default(),
            persist_base_state_id: None,
            input_message_count: None,
            presentation: AgentRunPresentation::Background,
        }),
        profile_id: Some("writer".to_string()),
        status: AgentRunStatus::Created,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    repo.create_run(&chat_run).await.expect("create chat run");
    let manifest = WorkspaceManifest {
        workspace_version: 1,
        run_id: chat_run.id.clone(),
        created_at: Utc::now(),
        input: WorkspaceInputManifest {
            mode: "prompt_snapshot".to_string(),
            prompt_snapshot_path: "input/prompt_snapshot.json".to_string(),
            resolved_profile_path: "input/resolved_profile.json".to_string(),
        },
        roots: vec![
            WorkspaceRootSpec {
                path: "output".to_string(),
                lifecycle: WorkspaceRootLifecycle::Run,
                scope: WorkspaceRootScope::Run,
                mount: WorkspaceRootMount::Materialized,
                visible: true,
                writable: true,
                commit: WorkspaceRootCommit::Never,
            },
            WorkspaceRootSpec {
                path: "persist".to_string(),
                lifecycle: WorkspaceRootLifecycle::Persistent,
                scope: WorkspaceRootScope::Chat,
                mount: WorkspaceRootMount::ProjectedOverlay,
                visible: true,
                writable: true,
                commit: WorkspaceRootCommit::OnRunCompleted,
            },
        ],
        artifacts: vec![ArtifactSpec {
            id: "main".to_string(),
            path: "output/main.md".to_string(),
            kind: "markdown".to_string(),
            target: ArtifactTarget::MessageBody,
            required: true,
            assembly_order: 0,
        }],
        commit_policy: CommitPolicy {
            default_target: ArtifactTarget::MessageBody,
            combine_template: None,
            store_artifacts_in_extra: true,
        },
    };
    let resolved = ResolvedAgentProfile {
        schema_version: AGENT_PROFILE_SCHEMA_VERSION,
        kind: AGENT_PROFILE_KIND.to_string(),
        id: AgentProfileId::parse("writer").unwrap(),
        display_name: "Writer".to_string(),
        description: None,
        preset: AgentPresetBinding {
            mode: AgentPresetBindingMode::CurrentPromptSnapshot,
            ref_: None,
            required: false,
            reasoning_effort: None,
        },
        model: AgentModelBinding {
            mode: AgentModelBindingMode::CurrentPromptSnapshot,
            connection_ref: None,
            model_id: None,
        },
        run: AgentRunPolicy {
            presentation: AgentRunPresentation::Background,
            stream: false,
            direct_runnable: true,
            model_retry: Default::default(),
        },
        context: AgentContextPolicy::default(),
        delegation: AgentDelegationPolicy::default(),
        instructions: AgentProfileInstructions {
            agent_system_prompt: None,
        },
        tools: AgentToolPolicy {
            allow: Vec::new(),
            deny: Vec::new(),
            tool_descriptions: BTreeMap::new(),
            external_result_inline_char_limit: 50_000,
        },
        skills: AgentSkillPolicy {
            visible: vec!["*".to_string()],
            deny: Vec::new(),
        },
        workspace: AgentWorkspacePolicy {
            visible_roots: vec!["output".to_string(), "persist".to_string()],
            writable_roots: vec!["output".to_string(), "persist".to_string()],
        },
        plan: AgentPlanPolicy {
            mode: AgentPlanMode::None,
            beta: true,
            nodes: Vec::new(),
        },
        output: Some(ResolvedAgentOutputPolicy {
            artifacts: manifest.artifacts.clone(),
            message_body_artifact_id: "main".to_string(),
            message_body_path: "output/main.md".to_string(),
        }),
        source_trace: AgentProfileSourceTrace {
            profile_source: "test".to_string(),
        },
    };
    repo.initialize_run(&chat_run, &manifest, &json!({"prompt": "hi"}), &resolved)
        .await
        .expect("init run");

    let fs_handle = repo
        .open_filesystem(&chat_run.id)
        .await
        .expect("open workspace fs");
    fs_handle
        .write_file(
            &WorkspacePath::parse("persist/notes.md").unwrap(),
            b"hello world",
            WorkspaceWriteGuard::Unchecked,
        )
        .await
        .expect("write persist file");

    let committed = repo
        .commit_persistent_changes(&chat_run.id, None)
        .await
        .expect("commit persistent changes");
    assert_eq!(committed.changes.len(), 1);
    repo.validate_persistent_state("ws_chat_1", &committed.state_id)
        .await
        .expect("validate persistent state");

    // Events + checkpoint.
    repo.append_event(
        &chat_run.id,
        AgentRunEventLevel::Info,
        "run_started",
        json!({"eventScope": {"invocationId": "inv_root"}}),
    )
    .await
    .expect("append evt 1");
    repo.append_event(
        &chat_run.id,
        AgentRunEventLevel::Info,
        "tool_called",
        json!({"eventScope": {"invocationId": "inv_child"}}),
    )
    .await
    .expect("append evt 2");
    let filtered = repo
        .read_events(
            &chat_run.id,
            AgentRunEventReadQuery {
                after_seq: None,
                before_seq: None,
                limit: 10,
                invocation_id: Some("inv_child".to_string()),
            },
        )
        .await
        .expect("filtered events");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].seq, 2);

    repo.save_run_checkpoint(&chat_run.id, br#"{"round":2}"#)
        .await
        .expect("save ckpt");
    assert_eq!(
        repo.load_run_checkpoint(&chat_run.id)
            .await
            .expect("load ckpt"),
        Some(br#"{"round":2}"#.to_vec())
    );

    // Copy + prune persistent states + slim heavy artifacts + delete workspace.
    repo.copy_persistent_states("ws_chat_1", "ws_chat_2")
        .await
        .expect("copy persistent states");
    repo.validate_persistent_state("ws_chat_2", &committed.state_id)
        .await
        .expect("validate copied state");

    let pruned = repo
        .prune_persistent_states(
            "ws_chat_2",
            AgentPersistentStatePruneRequest {
                retained_state_ids: Vec::new(),
                candidate_state_ids: vec![committed.state_id.clone()],
            },
        )
        .await
        .expect("prune state");
    assert_eq!(pruned.removed_state_ids, vec![committed.state_id]);

    let before_slim = repo.inspect_run_storage(&chat_run).await.expect("inspect");
    assert!(before_slim.heavy_artifacts.byte_count > 0);
    let slimmed = repo
        .slim_run_heavy_artifacts(&chat_run)
        .await
        .expect("slim");
    assert!(slimmed.byte_count > 0);
    // Core event history remains intact after slimming!
    assert_eq!(repo.read_all_events(&chat_run.id).await.unwrap().len(), 2);

    let listed = repo
        .list_runs(AgentRunListQuery {
            chat_ref: None,
            stable_chat_id: Some("stable_1".to_string()),
            statuses: None,
            before: None,
            limit: 10,
        })
        .await
        .expect("list runs");
    assert_eq!(listed.len(), 1);

    let deleted = repo
        .delete_chat_workspace("ws_chat_1")
        .await
        .expect("delete chat workspace");
    assert!(deleted.removed);
    assert_eq!(deleted.run_ids, vec!["run_chat_1".to_string()]);
    assert!(repo.list_all_runs().await.unwrap().is_empty());

    repo.delete_session("sess_1").await.expect("delete session");
    assert!(repo.list_sessions().await.unwrap().is_empty());
}

fn sample_profile(id: &str) -> AgentProfileDefinition {
    AgentProfileDefinition {
        schema_version: AGENT_PROFILE_SCHEMA_VERSION,
        kind: AGENT_PROFILE_KIND.to_string(),
        id: AgentProfileId::parse(id).expect("profile id"),
        display_name: "Writer".to_string(),
        description: None,
        preset: AgentPresetBinding {
            mode: AgentPresetBindingMode::CurrentPromptSnapshot,
            ref_: None,
            required: false,
            reasoning_effort: None,
        },
        model: AgentModelBinding {
            mode: AgentModelBindingMode::CurrentPromptSnapshot,
            connection_ref: None,
            model_id: None,
        },
        run: AgentRunPolicy {
            presentation: AgentRunPresentation::Background,
            stream: false,
            direct_runnable: true,
            model_retry: Default::default(),
        },
        context: AgentContextPolicy::default(),
        delegation: AgentDelegationPolicy::default(),
        instructions: AgentProfileInstructions {
            agent_system_prompt: None,
        },
        tools: AgentToolPolicy {
            allow: Vec::new(),
            deny: Vec::new(),
            tool_descriptions: BTreeMap::new(),
            external_result_inline_char_limit: 50_000,
        },
        skills: AgentSkillPolicy {
            visible: vec!["*".to_string()],
            deny: Vec::new(),
        },
        workspace: AgentWorkspacePolicy {
            visible_roots: vec!["output".to_string()],
            writable_roots: vec!["output".to_string()],
        },
        plan: AgentPlanPolicy {
            mode: AgentPlanMode::None,
            beta: true,
            nodes: Vec::new(),
        },
        output: AgentOutputPolicy {
            artifacts: vec![AgentOutputArtifact {
                id: "main".to_string(),
                path: "output/main.md".to_string(),
                kind: "markdown".to_string(),
                target: AgentOutputArtifactTarget::MessageBody,
                required: true,
                assembly_order: 0,
            }],
        },
    }
}
