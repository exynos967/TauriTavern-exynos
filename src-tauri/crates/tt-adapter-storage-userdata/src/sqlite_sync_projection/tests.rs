use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use tt_adapter_storage_core::commit_stage::PageGeneration;
use tt_adapter_storage_core::repositories::SqliteChatRepository;
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};
use tt_adapter_storage_core::{ALL_PRESET_TYPES, preset_type_db_key};
use tt_domain::errors::DomainError;
use tt_domain::models::preset::PresetType;
use tt_domain::models::settings::ChatBackupSettings;
use tt_ports::repositories::chat_commit_repository::{
    ChatCommitOperation, ChatCommitRepository, ChatCommitTarget,
};
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::sync::{SyncPrimaryStorageProjection, SyncProjectedMutation};

use super::SqliteSyncProjection;
use crate::sqlite_migration::import_flat_directory_overlay;

async fn commit_payload(repo: &SqliteChatRepository, target: ChatCommitTarget, bytes: &[u8]) {
    let begin = repo
        .begin(
            target,
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
        )
        .await
        .unwrap();
    repo.append(&begin.session_id, 0, bytes).await.unwrap();
    repo.finish(&begin.session_id, bytes.len() as u64)
        .await
        .unwrap();
}

fn read_revision(lib: &SqliteLibrary, kind: &str, owner: &str, stem: &str) -> i64 {
    lib.with_read(|conn| {
        conn.query_row(
            "SELECT revision FROM chats WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
            params![kind, owner, stem],
            |r| r.get(0),
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read rev", e))
    })
    .expect("read rev")
}

#[tokio::test]
async fn shared_chat_upsert_bumps_revision_once_and_invalidates_same_size_cursors() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let repo = SqliteChatRepository::new(
        Arc::clone(&lib),
        ChatBackupSettings::default(),
        Arc::new(PageGeneration::default()),
        1024 * 1024,
    );
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    // Exact equal-byte-length JSONL payloads (same byte_size!) for both character & group chats.
    let v1 = "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"A\",\"mes\":\"msg-1111\"}\n{\"name\":\"A\",\"mes\":\"msg-2222\"}\n{\"name\":\"A\",\"mes\":\"msg-3333\"}\n";
    let v2 = "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"A\",\"mes\":\"msg-AAAA\"}\n{\"name\":\"A\",\"mes\":\"msg-BBBB\"}\n{\"name\":\"A\",\"mes\":\"msg-CCCC\"}\n";
    let v3 = "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"A\",\"mes\":\"msg-XXXX\"}\n{\"name\":\"A\",\"mes\":\"msg-YYYY\"}\n{\"name\":\"A\",\"mes\":\"msg-ZZZZ\"}\n";
    let v4 = "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"A\",\"mes\":\"msg-9999\"}\n{\"name\":\"A\",\"mes\":\"msg-8888\"}\n{\"name\":\"A\",\"mes\":\"msg-7777\"}\n";
    assert_eq!(v1.len(), v2.len());
    assert_eq!(v1.len(), v3.len());
    assert_eq!(v1.len(), v4.len());

    // 1. Character chat: normal save increments revision by exact +1 (1 -> 2, NOT 3).
    let char_target = ChatCommitTarget::Character {
        character_id: "Alice".to_string(),
        file_name: "story".to_string(),
    };
    commit_payload(&repo, char_target.clone(), v1.as_bytes()).await;
    assert_eq!(read_revision(&lib, "character", "Alice", "story"), 1);
    commit_payload(&repo, char_target, v2.as_bytes()).await;
    assert_eq!(read_revision(&lib, "character", "Alice", "story"), 2);

    // Tail cursor issued at rev 2; same-size sync upsert bumps rev -> 3 and MUST invalidate cursor.
    let char_tail = repo
        .get_chat_payload_tail_lines("Alice", "story", 1)
        .await
        .unwrap();
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/chats/Alice/story.jsonl".to_string(),
                bytes: v3.as_bytes().to_vec(),
                modified_ms: 2_000,
            }],
            true,
        )
        .unwrap();
    assert_eq!(read_revision(&lib, "character", "Alice", "story"), 3);
    let char_sync_err = repo
        .get_chat_payload_before_lines("Alice", "story", char_tail.cursor, 1)
        .await
        .unwrap_err();
    assert!(matches!(char_sync_err, DomainError::InvalidData(_)));

    // Same-size archive overlay import bumps rev -> 4 and MUST invalidate fresh rev-3 cursor.
    let char_tail_3 = repo
        .get_chat_payload_tail_lines("Alice", "story", 1)
        .await
        .unwrap();
    let overlay = tempfile::tempdir().unwrap();
    fs::create_dir_all(overlay.path().join("default-user/chats/Alice")).unwrap();
    fs::write(
        overlay.path().join("default-user/chats/Alice/story.jsonl"),
        v4,
    )
    .unwrap();
    import_flat_directory_overlay(&lib, overlay.path()).unwrap();
    assert_eq!(read_revision(&lib, "character", "Alice", "story"), 4);
    let char_overlay_err = repo
        .get_chat_payload_before_lines("Alice", "story", char_tail_3.cursor, 1)
        .await
        .unwrap_err();
    assert!(matches!(char_overlay_err, DomainError::InvalidData(_)));

    // 2. Group chat: normal save (1 -> 2), same-size sync (2 -> 3), same-size overlay (3 -> 4).
    let group_target = ChatCommitTarget::Group {
        chat_id: "party".to_string(),
    };
    commit_payload(&repo, group_target.clone(), v1.as_bytes()).await;
    assert_eq!(read_revision(&lib, "group", "", "party"), 1);
    commit_payload(&repo, group_target, v2.as_bytes()).await;
    assert_eq!(read_revision(&lib, "group", "", "party"), 2);

    let group_tail = repo
        .get_group_chat_payload_tail_lines("party", 1)
        .await
        .unwrap();
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/group chats/party.jsonl".to_string(),
                bytes: v3.as_bytes().to_vec(),
                modified_ms: 2_000,
            }],
            true,
        )
        .unwrap();
    assert_eq!(read_revision(&lib, "group", "", "party"), 3);
    let group_sync_err = repo
        .get_group_chat_payload_before_lines("party", group_tail.cursor, 1)
        .await
        .unwrap_err();
    assert!(matches!(group_sync_err, DomainError::InvalidData(_)));

    let group_tail_3 = repo
        .get_group_chat_payload_tail_lines("party", 1)
        .await
        .unwrap();
    let overlay2 = tempfile::tempdir().unwrap();
    fs::create_dir_all(overlay2.path().join("default-user/group chats")).unwrap();
    fs::write(
        overlay2.path().join("default-user/group chats/party.jsonl"),
        v4,
    )
    .unwrap();
    import_flat_directory_overlay(&lib, overlay2.path()).unwrap();
    assert_eq!(read_revision(&lib, "group", "", "party"), 4);
    let group_overlay_err = repo
        .get_group_chat_payload_before_lines("party", group_tail_3.cursor, 1)
        .await
        .unwrap_err();
    assert!(matches!(group_overlay_err, DomainError::InvalidData(_)));
}

#[test]
fn mirror_chat_backup_coalesces_physical_extensions_and_is_idempotent() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let read_backup_meta = |name: &str| -> Option<(String, String)> {
        lib.with_read(|conn| {
            conn.query_row(
                "SELECT content_sig, last_message_preview FROM chat_backups WHERE file_name = ?1",
                [name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read backup", e))
        })
        .expect("query backup")
    };

    let v1 = "{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"backup-v1\"}\n";
    let v2 = "{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"backup-v2-plain\"}\n";
    let v3 = "{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"backup-v3-zst\"}\n";

    // Produce authentic `.jsonl.zst` payload for v3 via SQLite projection on a staging DB.
    let staging = tempfile::tempdir().expect("staging");
    let staging_lib = SqliteLibrary::open(staging.path()).expect("open staging");
    let staging_proj = SqliteSyncProjection::new(Arc::clone(&staging_lib));
    staging_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/backups/chat_Alice_2026.jsonl".to_string(),
                bytes: v3.as_bytes().to_vec(),
                modified_ms: 3_000,
            }],
            true,
        )
        .unwrap();
    let v3_zst = staging_proj
        .project_selected(&|rel| rel.starts_with("default-user/backups/"), true)
        .unwrap()
        .into_iter()
        .find(|f| f.relative_path == "default-user/backups/chat_Alice_2026.jsonl.zst")
        .expect("projected zst")
        .bytes;

    // Seed initial backup in SQLite (stored compressed and projected as `.jsonl.zst`).
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/backups/chat_Alice_2026.jsonl".to_string(),
                bytes: v1.as_bytes().to_vec(),
                modified_ms: 1_000,
            }],
            true,
        )
        .unwrap();
    assert_eq!(
        read_backup_meta("chat_Alice_2026.jsonl"),
        Some((sha256_hex(v1.as_bytes()), "backup-v1".to_string()))
    );

    // 1. Mirror from legacy peer: sends `.jsonl` AND deletes `.jsonl.zst` in the same batch.
    let mirror_to_plain = vec![
        SyncProjectedMutation::Upsert {
            relative_path: "default-user/backups/chat_Alice_2026.jsonl".to_string(),
            bytes: v2.as_bytes().to_vec(),
            modified_ms: 2_000,
        },
        SyncProjectedMutation::Delete {
            relative_path: "default-user/backups/chat_Alice_2026.jsonl.zst".to_string(),
        },
    ];
    projection.apply_mutations(&mirror_to_plain, true).unwrap();
    assert_eq!(
        read_backup_meta("chat_Alice_2026.jsonl"),
        Some((sha256_hex(v2.as_bytes()), "backup-v2-plain".to_string())),
        "mirror delete of .jsonl.zst must not wipe freshly upserted .jsonl backup"
    );

    // Repeat identical Mirror batch -> idempotent, backup still intact.
    projection.apply_mutations(&mirror_to_plain, true).unwrap();
    assert_eq!(
        read_backup_meta("chat_Alice_2026.jsonl"),
        Some((sha256_hex(v2.as_bytes()), "backup-v2-plain".to_string()))
    );

    // 2. Mirror back in opposite direction: sends `.jsonl.zst` AND deletes `.jsonl`.
    let mirror_to_zst = vec![
        SyncProjectedMutation::Delete {
            relative_path: "default-user/backups/chat_Alice_2026.jsonl".to_string(),
        },
        SyncProjectedMutation::Upsert {
            relative_path: "default-user/backups/chat_Alice_2026.jsonl.zst".to_string(),
            bytes: v3_zst,
            modified_ms: 3_000,
        },
    ];
    projection.apply_mutations(&mirror_to_zst, true).unwrap();
    assert_eq!(
        read_backup_meta("chat_Alice_2026.jsonl"),
        Some((sha256_hex(v3.as_bytes()), "backup-v3-zst".to_string()))
    );

    // 3. Pure delete with no upsert removes the logical backup cleanly.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: "default-user/backups/chat_Alice_2026.jsonl.zst".to_string(),
            }],
            true,
        )
        .unwrap();
    assert_eq!(read_backup_meta("chat_Alice_2026.jsonl"), None);
}

#[test]
fn agent_run_index_projects_canonical_run_and_preserves_summary_cache() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let run_1 = r#"{"id":"run-1","workspaceId":"ws-1","status":"completed"}"#;
    let run_2 = r#"{"id":"run-2","workspaceId":"ws-1","status":"completed"}"#;
    let summary_2 = r#"{"schemaVersion":1,"runId":"run-2","sourceRunUpdatedAt":"2026-01-01T00:00:00Z","commitCount":1}"#;
    let index_path_1 = "_tauritavern/agent-workspaces/index/runs/run-1.json";
    let index_path_2 = "_tauritavern/agent-workspaces/index/runs/run-2.json";
    let run_path_1 = "_tauritavern/agent-workspaces/chats/ws-1/runs/run-1/run.json";
    let run_path_2 = "_tauritavern/agent-workspaces/chats/ws-1/runs/run-2/run.json";
    let events_path_2 = "_tauritavern/agent-workspaces/chats/ws-1/runs/run-2/events.jsonl";
    assert!(projection.owns_sync_path(index_path_1));

    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO agent_runs
                (run_id, scope_kind, scope_id, status, created_at_ms, updated_at_ms, raw_json, summary_json)
             VALUES (?1, 'chat', 'ws-1', 'completed', 100, 1000, ?2, NULL),
                    (?3, 'chat', 'ws-1', 'completed', 200, 2000, ?4, ?5)",
            params!["run-1", run_1, "run-2", run_2, summary_2],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed runs", e))?;
        Ok(())
    })
    .unwrap();

    // Child-only sync creates a `{}` placeholder row that must not be projected as a run.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path:
                    "_tauritavern/agent-workspaces/chats/ws-1/runs/run-ghost/manifest.json"
                        .to_string(),
                bytes: br#"{"roots":[]}"#.to_vec(),
                modified_ms: 500,
            }],
            true,
        )
        .unwrap();

    let is_journal = |rel: &str| {
        rel.starts_with("_tauritavern/agent-workspaces/index/runs/")
            || rel.ends_with("/run.json")
            || rel.ends_with("/events.jsonl")
    };
    let projected: BTreeMap<String, Vec<u8>> = projection
        .project_selected(&is_journal, true)
        .unwrap()
        .into_iter()
        .map(|f| (f.relative_path, f.bytes))
        .collect();
    assert_eq!(
        projected.get(run_path_1).map(Vec::as_slice),
        Some(run_1.as_bytes())
    );
    assert_eq!(
        projected.get(index_path_1).map(Vec::as_slice),
        Some(run_1.as_bytes())
    );
    assert_eq!(
        projected.get(run_path_2).map(Vec::as_slice),
        Some(run_2.as_bytes())
    );
    assert_eq!(
        projected.get(index_path_2).map(Vec::as_slice),
        Some(run_2.as_bytes()),
        "index/runs must project canonical AgentRun JSON instead of summary_json"
    );
    assert!(
        !projected.contains_key("_tauritavern/agent-workspaces/chats/ws-1/runs/run-ghost/run.json")
    );
    assert!(!projected.contains_key("_tauritavern/agent-workspaces/index/runs/run-ghost.json"));

    let read_run = |id: &str| -> Option<(String, Option<String>, i64)> {
        lib.with_read(|conn| {
            conn.query_row(
                "SELECT raw_json, summary_json, created_at_ms FROM agent_runs WHERE run_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read run", e))
        })
        .unwrap()
    };

    // Incoming index upsert (canonical AgentRun) and index-only delete leave summary_json & row intact.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: index_path_2.to_string(),
                bytes: run_2.as_bytes().to_vec(),
                modified_ms: 2_500,
            }],
            true,
        )
        .unwrap();
    assert_eq!(
        read_run("run-2").and_then(|r| r.1),
        Some(summary_2.to_string())
    );

    projection
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: index_path_2.to_string(),
            }],
            true,
        )
        .unwrap();
    assert_eq!(
        read_run("run-2").and_then(|r| r.1),
        Some(summary_2.to_string())
    );

    // Invalid JSON in index/runs still fails fast.
    assert!(matches!(
        projection.apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: index_path_2.to_string(),
                bytes: b"{bad".to_vec(),
                modified_ms: 2_600,
            }],
            true,
        ),
        Err(DomainError::InvalidData(_))
    ));

    // Upserting events.jsonl invalidates the derived summary_json cache.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: events_path_2.to_string(),
                bytes: b"{\"seq\":1,\"eventType\":\"done\"}\n".to_vec(),
                modified_ms: 2_700,
            }],
            true,
        )
        .unwrap();
    assert_eq!(read_run("run-2").and_then(|r| r.1), None);

    // Re-seed stale summary_json, then upsert run.json: clears summary_json and keeps original
    // created_at_ms on real rows while replacing created_at_ms on `{}` placeholder rows.
    lib.with_tx(|tx| {
        tx.execute(
            "UPDATE agent_runs SET summary_json = ?1 WHERE run_id = 'run-2'",
            [summary_2],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("reseed summary", e))?;
        Ok(())
    })
    .unwrap();
    let run_2_updated = r#"{"id":"run-2","workspaceId":"ws-1","status":"failed"}"#;
    let run_ghost_real = r#"{"id":"run-ghost","workspaceId":"ws-1","status":"completed"}"#;
    projection
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: run_path_2.to_string(),
                    bytes: run_2_updated.as_bytes().to_vec(),
                    modified_ms: 3_000,
                },
                SyncProjectedMutation::Upsert {
                    relative_path:
                        "_tauritavern/agent-workspaces/chats/ws-1/runs/run-ghost/run.json"
                            .to_string(),
                    bytes: run_ghost_real.as_bytes().to_vec(),
                    modified_ms: 3_500,
                },
            ],
            true,
        )
        .unwrap();
    assert_eq!(
        read_run("run-2"),
        Some((run_2_updated.to_string(), None, 200))
    );
    assert_eq!(
        read_run("run-ghost"),
        Some((run_ghost_real.to_string(), None, 3_500))
    );

    // Deleting run.json deletes the canonical agent_runs row.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: run_path_1.to_string(),
            }],
            true,
        )
        .unwrap();
    assert_eq!(read_run("run-1"), None);
}

#[tokio::test]
async fn agent_persistent_state_manifest_round_trips_and_validates_empty_vs_missing_files() {
    use tt_ports::repositories::workspace_repository::WorkspaceRepository;

    use crate::repositories::SqliteAgentRepository;

    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));
    let repo = SqliteAgentRepository::new(
        Arc::clone(&lib),
        temp.path().join("_tauritavern/agent-workspaces"),
    );

    let empty_path =
        "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/state-empty/manifest.json";
    let files_path =
        "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/state-files/manifest.json";
    assert!(projection.owns_sync_path(empty_path));
    assert!(!projection.owns_sync_path(
        "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/state-empty/persist/note.md"
    ));
    assert!(!projection.owns_sync_path(
        "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/state-empty/persist/manifest.json"
    ));
    assert!(!projection.owns_sync_path(
        "_tauritavern/agent-workspaces/chats/ws-1/persistent-states/.state-empty.tmp-1/manifest.json"
    ));

    let empty_manifest = r#"{"version":2,"stateId":"state-empty","runId":"run-1","createdAt":"2026-01-01T00:00:00Z","files":[],"directories":[],"changes":[]}"#;
    let files_manifest = r#"{"version":2,"stateId":"state-files","runId":"run-2","createdAt":"2026-01-01T00:00:00Z","files":[{"path":"persist/a.txt","sha256":"abc","bytes":3}],"directories":[],"changes":[]}"#;
    projection
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: empty_path.to_string(),
                    bytes: empty_manifest.as_bytes().to_vec(),
                    modified_ms: 4_000,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: files_path.to_string(),
                    bytes: files_manifest.as_bytes().to_vec(),
                    modified_ms: 4_500,
                },
            ],
            true,
        )
        .unwrap();

    let is_persist = |rel: &str| rel.contains("/persistent-states/");
    let projected = projection.project_selected(&is_persist, true).unwrap();
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].relative_path, empty_path);
    assert_eq!(projected[0].bytes, empty_manifest.as_bytes());
    assert_eq!(projected[0].modified_ms, 4_000);
    assert!(
        projection
            .project_selected(&|_| false, true)
            .unwrap()
            .is_empty()
    );

    // Empty persistent state has no payload files, so it stays valid without an on-disk dir.
    repo.validate_persistent_state("ws-1", "state-empty")
        .await
        .unwrap();

    // Non-empty persistent state still fails fast when its payload directory is absent.
    let missing_err = repo
        .validate_persistent_state("ws-1", "state-files")
        .await
        .unwrap_err();
    assert!(
        missing_err
            .to_string()
            .contains("agent.persistent_state_not_found")
    );

    // Deleting the manifest removes it from SQLite and projection.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: empty_path.to_string(),
            }],
            true,
        )
        .unwrap();
    assert!(
        repo.validate_persistent_state("ws-1", "state-empty")
            .await
            .unwrap_err()
            .to_string()
            .contains("agent.persistent_state_not_found")
    );
    assert_eq!(
        projection
            .project_selected(&is_persist, true)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn chat_state_versions_and_manifest_sync_round_trip_in_either_order() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let state_path =
        "_tauritavern/agent-workspaces/chats/ws-chat/persistent-states/state-v2/state.json";
    let manifest_path =
        "_tauritavern/agent-workspaces/chats/ws-chat/persistent-states/state-v2/manifest.json";
    assert!(projection.owns_sync_path(state_path));
    assert!(projection.owns_sync_path(manifest_path));

    let state_json = br#"{"parentStateId":"state-v1","runId":"run-9","variables":{"gold":42,"mood":"happy"},"sceneWorkingSet":{"timedWorldInfo":{"sticky":{"lore#1":3},"cooldown":{}},"activeAnchors":["tavern"],"persistentInjects":[]},"createdAtMs":7000}"#;
    let manifest_json = br#"{"version":2,"stateId":"state-v2","baseStateId":"state-v1","runId":"run-9","createdAt":"2026-01-01T00:00:00Z","files":[],"directories":[],"changes":[]}"#;

    // Apply state.json first, then manifest.json (must preserve variables & scene_working_set).
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: state_path.to_string(),
                bytes: state_json.to_vec(),
                modified_ms: 7_000,
            }],
            true,
        )
        .unwrap();
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: manifest_path.to_string(),
                bytes: manifest_json.to_vec(),
                modified_ms: 7_100,
            }],
            true,
        )
        .unwrap();

    let is_persist = |rel: &str| rel.contains("/persistent-states/");
    let projected = projection.project_selected(&is_persist, true).unwrap();
    assert_eq!(projected.len(), 2);
    let projected_state = projected
        .iter()
        .find(|f| f.relative_path == state_path)
        .expect("projected state.json");
    let parsed_state: serde_json::Value = serde_json::from_slice(&projected_state.bytes).unwrap();
    assert_eq!(parsed_state["parentStateId"], "state-v1");
    assert_eq!(parsed_state["variables"]["gold"], 42);
    assert_eq!(
        parsed_state["sceneWorkingSet"]["timedWorldInfo"]["sticky"]["lore#1"],
        3
    );
    assert_eq!(
        parsed_state["sceneWorkingSet"]["activeAnchors"][0],
        "tavern"
    );

    // Deleting manifest.json must keep the state payload intact; deleting state.json then removes the row.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: manifest_path.to_string(),
            }],
            true,
        )
        .unwrap();
    let after_manifest_del = projection.project_selected(&is_persist, true).unwrap();
    assert_eq!(after_manifest_del.len(), 1);
    assert_eq!(after_manifest_del[0].relative_path, state_path);

    projection
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: state_path.to_string(),
            }],
            true,
        )
        .unwrap();
    assert!(
        projection
            .project_selected(&is_persist, true)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn world_info_l1_overlay_round_trips_applies_after_book_and_reverts_on_delete() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let book_path = "default-user/worlds/lore.json";
    let overlay_path = "default-user/worlds/.tauritavern/lore.l1.json";
    assert!(projection.owns_sync_path(book_path));
    assert!(projection.owns_sync_path(overlay_path));

    let long_content = "Ancient kingdom chronicle. ".repeat(60);
    let book_json = serde_json::json!({
        "entries": {
            "0": {
                "uid": 0,
                "key": ["kingdom"],
                "comment": "Kingdom",
                "content": long_content,
                "constant": false,
                "selective": true,
                "disable": false,
                "order": 100
            }
        }
    });
    let book_bytes = serde_json::to_vec(&book_json).unwrap();
    let overlay_bytes = serde_json::to_vec(&serde_json::json!({
        "entries": {
            "0": {
                "l1Card": "Custom concise summary of the ancient kingdom",
                "l1Source": "manual"
            }
        }
    }))
    .unwrap();

    // Feed overlay BEFORE book in the mutation batch; coalesce must apply book first.
    projection
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: overlay_path.to_string(),
                    bytes: overlay_bytes,
                    modified_ms: 8_500,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: book_path.to_string(),
                    bytes: book_bytes,
                    modified_ms: 8_000,
                },
            ],
            true,
        )
        .unwrap();

    let is_world = |rel: &str| rel.starts_with("default-user/worlds/");
    let projected = projection.project_selected(&is_world, true).unwrap();
    assert_eq!(projected.len(), 2);
    let overlay_file = projected
        .iter()
        .find(|f| f.relative_path == overlay_path)
        .expect("projected L1 overlay");
    let parsed_overlay: serde_json::Value = serde_json::from_slice(&overlay_file.bytes).unwrap();
    assert_eq!(
        parsed_overlay["entries"]["0"]["l1Card"],
        "Custom concise summary of the ancient kingdom"
    );
    assert_eq!(parsed_overlay["entries"]["0"]["l1Source"], "manual");

    // Deleting the overlay reverts the entry back to `auto` and stops emitting the sidecar.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: overlay_path.to_string(),
            }],
            true,
        )
        .unwrap();
    let after_del = projection.project_selected(&is_world, true).unwrap();
    assert_eq!(after_del.len(), 1);
    assert_eq!(after_del[0].relative_path, book_path);

    let l1_source: String = lib
        .with_read(|conn| {
            conn.query_row(
                "SELECT l1_source FROM world_entries WHERE book_name = 'lore' AND entry_key = '0'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| DomainError::InternalError(e.to_string()))
        })
        .unwrap();
    assert_eq!(l1_source, "auto");

    // Cross-batch out-of-order: overlay arrives in batch 1 before book arrives in batch 2.
    let cross_book_path = "default-user/worlds/chronicle.json";
    let cross_overlay_path = "default-user/worlds/.tauritavern/chronicle.l1.json";
    let cross_overlay_bytes = serde_json::to_vec(&serde_json::json!({
        "entries": {
            "0": {
                "l1Card": "Staged L1 applied once book lands",
                "l1Source": "llm"
            }
        }
    }))
    .unwrap();
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: cross_overlay_path.to_string(),
                bytes: cross_overlay_bytes,
                modified_ms: 9_000,
            }],
            true,
        )
        .unwrap();
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: cross_book_path.to_string(),
                bytes: serde_json::to_vec(&book_json).unwrap(),
                modified_ms: 9_100,
            }],
            true,
        )
        .unwrap();

    let (cross_src, cross_l1, pending_left): (String, String, i64) = lib
        .with_read(|conn| {
            let (src, card): (String, String) = conn
                .query_row(
                    "SELECT l1_source, l1_card FROM world_entries WHERE book_name = 'chronicle' AND entry_key = '0'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| DomainError::InternalError(e.to_string()))?;
            let pending: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM native_settings WHERE key = 'sync_pending_world_l1:chronicle'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| DomainError::InternalError(e.to_string()))?;
            Ok((src, card, pending))
        })
        .unwrap();
    assert_eq!(cross_src, "llm");
    assert_eq!(cross_l1, "Staged L1 applied once book lands");
    assert_eq!(pending_left, 0);
}

#[test]
fn presets_sync_round_trip_selective_filtering_revision_bump_and_delete() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    // All 8 PresetType canonical paths are owned; traversal/invalid/nested paths are rejected.
    for preset_type in &ALL_PRESET_TYPES {
        let valid_path = format!("default-user/{}/Sample.json", preset_type.directory_name());
        assert!(
            projection.owns_sync_path(&valid_path),
            "expected owns_sync_path true for {valid_path}"
        );
    }
    assert!(projection.owns_sync_path("default-user/OpenAI Settings/【明月青秋】.json"));
    for invalid in [
        "default-user/OpenAI Settings/nested/Sample.json",
        "default-user/OpenAI Settings/..json",
        "default-user/OpenAI Settings/...json",
        "default-user/OpenAI Settings/foo..bar.json",
        "default-user/OpenAI Settings/   .json",
        "default-user/OpenAI Settings/Sample.txt",
        "default-user/movingUI/Layout.json",
    ] {
        assert!(
            !projection.owns_sync_path(invalid),
            "expected owns_sync_path false for {invalid}"
        );
    }

    let openai_path = "default-user/OpenAI Settings/Creative.json";
    let unicode_openai_path = "default-user/OpenAI Settings/【明月青秋】.json";
    let instruct_path = "default-user/instruct/Alpaca.json";
    let openai_v1 = br#"{"name":"Creative","temperature":0.7}"#;
    let openai_v2 = br#"{"name":"Creative","temperature":1.15}"#;
    let unicode_v1 = r#"{"name":"【明月青秋】","temperature":0.6}"#.as_bytes();
    let instruct_v1 = b"{\"name\":\"Alpaca\",\"input_sequence\":\"### Instruction:\"}";

    // 1. Initial upsert inserts rows with revision = 1 and exact sha256.
    projection
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: openai_path.to_string(),
                    bytes: openai_v1.to_vec(),
                    modified_ms: 10_000,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: unicode_openai_path.to_string(),
                    bytes: unicode_v1.to_vec(),
                    modified_ms: 10_500,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: instruct_path.to_string(),
                    bytes: instruct_v1.to_vec(),
                    modified_ms: 11_000,
                },
            ],
            true,
        )
        .unwrap();

    let read_preset_row = |preset_type: &PresetType,
                           name: &str|
     -> Option<(String, String, i64, i64)> {
        lib.with_read(|conn| {
            conn.query_row(
                "SELECT raw_json, sha256, revision, updated_at_ms
                 FROM presets
                 WHERE preset_type = ?1 AND name = ?2",
                params![preset_type_db_key(preset_type), name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read preset row", e))
        })
        .unwrap()
    };

    assert_eq!(
        read_preset_row(&PresetType::OpenAI, "Creative"),
        Some((
            String::from_utf8_lossy(openai_v1).into_owned(),
            sha256_hex(openai_v1),
            1,
            10_000,
        ))
    );
    assert_eq!(
        read_preset_row(&PresetType::Instruct, "Alpaca"),
        Some((
            String::from_utf8_lossy(instruct_v1).into_owned(),
            sha256_hex(instruct_v1),
            1,
            11_000,
        ))
    );

    // 2. Selective dataset filtering: selecting only OpenAI excludes instruct and vice versa.
    let only_openai = projection
        .project_selected(
            &|rel| rel.starts_with("default-user/OpenAI Settings/"),
            true,
        )
        .unwrap();
    assert_eq!(only_openai.len(), 2);
    assert!(
        only_openai
            .iter()
            .any(|f| f.relative_path == openai_path && f.bytes == openai_v1)
    );
    assert!(
        only_openai
            .iter()
            .any(|f| f.relative_path == unicode_openai_path && f.bytes == unicode_v1)
    );

    let only_instruct = projection
        .project_selected(&|rel| rel.starts_with("default-user/instruct/"), true)
        .unwrap();
    assert_eq!(only_instruct.len(), 1);
    assert_eq!(only_instruct[0].relative_path, instruct_path);
    assert_eq!(only_instruct[0].bytes, instruct_v1);
    assert_eq!(only_instruct[0].modified_ms, 11_000);

    assert!(
        projection
            .project_selected(&|_| false, true)
            .unwrap()
            .is_empty()
    );

    // 3. Updating existing preset increments revision (1 -> 2) and updates sha256 + payload.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: openai_path.to_string(),
                bytes: openai_v2.to_vec(),
                modified_ms: 12_000,
            }],
            true,
        )
        .unwrap();
    assert_eq!(
        read_preset_row(&PresetType::OpenAI, "Creative"),
        Some((
            String::from_utf8_lossy(openai_v2).into_owned(),
            sha256_hex(openai_v2),
            2,
            12_000,
        ))
    );

    // Invalid JSON payload fails fast without mutating SQLite.
    assert!(matches!(
        projection.apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: openai_path.to_string(),
                bytes: b"{not-json".to_vec(),
                modified_ms: 12_500,
            }],
            true,
        ),
        Err(DomainError::InvalidData(_))
    ));
    assert_eq!(
        read_preset_row(&PresetType::OpenAI, "Creative").unwrap().2,
        2
    );

    // 4. Delete removes only the targeted preset while preserving siblings & other types.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: openai_path.to_string(),
            }],
            true,
        )
        .unwrap();
    assert_eq!(read_preset_row(&PresetType::OpenAI, "Creative"), None);
    assert!(read_preset_row(&PresetType::OpenAI, "【明月青秋】").is_some());
    assert!(read_preset_row(&PresetType::Instruct, "Alpaca").is_some());

    let remaining_openai = projection
        .project_selected(
            &|rel| rel.starts_with("default-user/OpenAI Settings/"),
            true,
        )
        .unwrap();
    assert_eq!(remaining_openai.len(), 1);
    assert_eq!(remaining_openai[0].relative_path, unicode_openai_path);
}

#[test]
fn preset_sync_rejects_conflicting_body_name_and_non_object_payloads_without_mutating_sqlite() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let alpha_path = "default-user/OpenAI Settings/Alpha.json";

    let count_presets = || -> i64 {
        lib.with_read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM presets", [], |r| r.get(0))
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count presets", e))
        })
        .unwrap()
    };

    // Conflicting JSON body `"name": "Beta"` for path `Alpha.json` must fail fast and leave SQLite untouched.
    let err = projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: alpha_path.to_string(),
                bytes: br#"{"name":"Beta","temperature":0.9}"#.to_vec(),
                modified_ms: 1_000,
            }],
            true,
        )
        .expect_err("conflicting preset body name must fail fast");
    assert!(matches!(err, DomainError::InvalidData(_)));
    assert!(
        err.to_string().contains("Beta") && err.to_string().contains("Alpha"),
        "error message should describe conflicting names: {err}"
    );
    assert_eq!(count_presets(), 0);

    // Whitespace-padded JSON body `"name": " Alpha "` for path `Alpha.json` must also fail fast
    // without mutating SQLite (symmetric raw-string comparison for non-empty names).
    let err = projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: alpha_path.to_string(),
                bytes: br#"{"name":" Alpha ","temperature":0.95}"#.to_vec(),
                modified_ms: 1_050,
            }],
            true,
        )
        .expect_err("whitespace-mismatched preset body name must fail fast");
    assert!(matches!(err, DomainError::InvalidData(_)));
    assert_eq!(count_presets(), 0);

    // Non-object JSON payload must also fail fast and leave SQLite untouched.
    let err = projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: alpha_path.to_string(),
                bytes: b"[1, 2, 3]".to_vec(),
                modified_ms: 1_100,
            }],
            true,
        )
        .expect_err("non-object preset JSON must fail fast");
    assert!(matches!(err, DomainError::InvalidData(_)));
    assert_eq!(count_presets(), 0);

    // Exact whitespace-padded match (`" Alpha "` path + `" Alpha "` body) must succeed and project identically.
    let padded_path = "default-user/OpenAI Settings/ Alpha .json";
    let padded_bytes = br#"{"name":" Alpha ","temperature":0.85}"#;
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: padded_path.to_string(),
                bytes: padded_bytes.to_vec(),
                modified_ms: 1_500,
            }],
            true,
        )
        .expect("exact whitespace-padded preset name must succeed");
    let projected_padded = projection
        .project_selected(
            &|rel| rel.starts_with("default-user/OpenAI Settings/"),
            true,
        )
        .unwrap();
    assert_eq!(projected_padded.len(), 1);
    assert_eq!(projected_padded[0].relative_path, padded_path);
    assert_eq!(projected_padded[0].bytes, padded_bytes);
    assert_eq!(count_presets(), 1);

    // Clean up padded row so subsequent single-row projection assertions check `Alpha.json` cleanly.
    projection
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: padded_path.to_string(),
            }],
            true,
        )
        .unwrap();
    assert_eq!(count_presets(), 0);

    // Omitted `"name"`, empty/whitespace `"name"`, and matching `"name"` succeed without mutating bytes.
    for (bytes, ts) in [
        (br#"{"temperature":0.5}"#.as_slice(), 2_000u64),
        (br#"{"name":"   ","temperature":0.6}"#.as_slice(), 2_100u64),
        (
            br#"{"name":"Alpha","temperature":0.7}"#.as_slice(),
            2_200u64,
        ),
    ] {
        projection
            .apply_mutations(
                &[SyncProjectedMutation::Upsert {
                    relative_path: alpha_path.to_string(),
                    bytes: bytes.to_vec(),
                    modified_ms: ts,
                }],
                true,
            )
            .unwrap();
        let projected = projection
            .project_selected(
                &|rel| rel.starts_with("default-user/OpenAI Settings/"),
                true,
            )
            .unwrap();
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].relative_path, alpha_path);
        assert_eq!(projected[0].bytes, bytes);
    }
    assert_eq!(count_presets(), 1);
}

#[test]
fn scan_selected_metadata_and_on_demand_read_match_full_projection_byte_for_byte() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let chat_bytes = r#"{"chat_metadata":{"integrity":"c1"}}
{"name":"Alice","mes":"hello 中文 🚀"}
{"name":"User","mes":"reply"}
"#
    .as_bytes();
    let world_bytes = br#"{"entries":{"0":{"uid":0,"key":["dragon"],"content":"ancient lore"}}}"#;
    let l1_bytes = br#"{"entries":{"0":{"l1Card":"Dragon lore","l1Source":"manual","l1ContentSha256":"abc"}}}"#;
    let backup_bytes = br#"{"chat_metadata":{}}
{"name":"Alice","mes":"backup line"}
"#;
    let mcp_reg = br#"{"id":"srv1","name":"MCP 1"}"#;
    let mcp_cat = br#"{"tools":["t1"]}"#;

    // Seed diverse SQLite-backed domains, including MCP catalog BEFORE registration
    // (verifying coalesce orders McpRegistration before McpCatalog!).
    projection
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/settings.json".to_string(),
                    bytes: br#"{"power_user":{"theme":"Dark Lite"}}"#.to_vec(),
                    modified_ms: 1_000,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/themes/Dark Lite.json".to_string(),
                    bytes: br#"{"name":"Dark Lite"}"#.to_vec(),
                    modified_ms: 1_100,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/chats/Alice/story.jsonl".to_string(),
                    bytes: chat_bytes.to_vec(),
                    modified_ms: 1_200,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/chats/Alice/.tauritavern/c1/ns/k.json".to_string(),
                    bytes: br#"{"v":1}"#.to_vec(),
                    modified_ms: 1_300,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/worlds/Eldoria.json".to_string(),
                    bytes: world_bytes.to_vec(),
                    modified_ms: 1_400,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/worlds/.tauritavern/Eldoria.l1.json".to_string(),
                    bytes: l1_bytes.to_vec(),
                    modified_ms: 1_500,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/backups/chat_Alice_2026.jsonl".to_string(),
                    bytes: backup_bytes.to_vec(),
                    modified_ms: 1_600,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "_tauritavern/extension-store/myext/kv/tbl/key1.json"
                        .to_string(),
                    bytes: br#"{"ok":true}"#.to_vec(),
                    modified_ms: 1_700,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "_tauritavern/mcp/catalogs/srv1.json".to_string(),
                    bytes: mcp_cat.to_vec(),
                    modified_ms: 1_800,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "_tauritavern/mcp/registrations/srv1.json".to_string(),
                    bytes: mcp_reg.to_vec(),
                    modified_ms: 1_800,
                },
            ],
            true,
        )
        .expect("seed diverse sync records");

    // Seed: (a) terminal vs active agent_runs, (b) legacy API-ID preset, (c) preset with conflicting embedded name.
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO agent_runs (run_id, scope_kind, scope_id, status, created_at_ms, updated_at_ms, raw_json)
             VALUES ('run-done', 'chat', 'ws1', 'completed', 100, 2000, '{\"id\":\"run-done\",\"status\":\"completed\"}'),
                    ('run-live', 'chat', 'ws1', 'running', 100, 2100, '{\"id\":\"run-live\",\"status\":\"running\"}')",
            [],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed agent_runs", e))?;
        tx.execute(
            "INSERT INTO agent_run_events (run_id, seq, raw_json)
             VALUES ('run-done', 1, '{\"seq\":1,\"msg\":\"ok\"}'),
                    ('run-live', 1, '{\"seq\":1,\"msg\":\"busy\"}')",
            [],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed events", e))?;
        tx.execute(
            "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
             VALUES ('openai', 'LegacyApi', '{\"name\":\"LegacyApi\",\"temperature\":0.7}', 'h1', 1, 2200),
                    ('OpenAI Settings', 'Renamed', '{\"name\":\"OldName\",\"temperature\":0.8}', 'h2', 1, 2300)",
            [],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed presets", e))?;
        Ok(())
    })
    .expect("seed edge-case rows");

    let full = projection.project_selected(&|_| true, true).unwrap();
    let scanned = projection.scan_selected_metadata(&|_| true, true).unwrap();

    let full_map: BTreeMap<String, (u64, u64, Vec<u8>)> = full
        .into_iter()
        .map(|f| {
            (
                f.relative_path,
                (f.bytes.len() as u64, f.modified_ms, f.bytes),
            )
        })
        .collect();
    let scanned_map: BTreeMap<String, (u64, u64)> = scanned
        .into_iter()
        .map(|e| (e.relative_path, (e.size_bytes, e.modified_ms)))
        .collect();

    // 1. Metadata scan must match full projection paths, exact byte lengths, and modified_ms 1:1.
    assert_eq!(scanned_map.len(), full_map.len());
    for (path, (expected_len, expected_mtime, expected_bytes)) in &full_map {
        let actual_meta = scanned_map
            .get(path)
            .unwrap_or_else(|| panic!("missing scanned entry for {path}"));
        assert_eq!(
            actual_meta,
            &(*expected_len, *expected_mtime),
            "metadata mismatch for {path}"
        );
        let on_demand = projection
            .read_projected_file(path, true)
            .unwrap()
            .unwrap_or_else(|| panic!("missing on-demand file for {path}"));
        assert_eq!(on_demand.relative_path, *path);
        assert_eq!(on_demand.modified_ms, *expected_mtime);
        assert_eq!(
            on_demand.bytes, *expected_bytes,
            "on-demand bytes mismatch for {path}"
        );
    }

    // 2. Active `running` agent run is excluded; terminal `completed` run is included.
    assert!(
        full_map.contains_key("_tauritavern/agent-workspaces/chats/ws1/runs/run-done/run.json")
    );
    assert!(
        full_map.contains_key("_tauritavern/agent-workspaces/chats/ws1/runs/run-done/events.jsonl")
    );
    assert!(
        !full_map.contains_key("_tauritavern/agent-workspaces/chats/ws1/runs/run-live/run.json")
    );
    assert!(
        !full_map
            .contains_key("_tauritavern/agent-workspaces/chats/ws1/runs/run-live/events.jsonl")
    );

    // 3. MCP catalog was preserved despite arriving before registration (projected on canonical zero-fork path).
    assert_eq!(
        full_map
            .get("_tauritavern/extension-store/.tauritavern/mcp/catalogs/srv1.json")
            .map(|x| x.2.as_slice()),
        Some(mcp_cat.as_slice())
    );

    // 4. Legacy API-ID preset and conflicting-name preset both project cleanly and apply on receiver.
    let legacy_path = "default-user/OpenAI Settings/LegacyApi.json";
    let renamed_path = "default-user/OpenAI Settings/Renamed.json";
    assert!(full_map.contains_key(legacy_path));
    let renamed_bytes = &full_map.get(renamed_path).expect("renamed preset").2;
    let renamed_json: serde_json::Value = serde_json::from_slice(renamed_bytes).unwrap();
    assert_eq!(renamed_json["name"], "Renamed");

    // Apply normalized preset into a fresh receiver DB — must succeed without rolling back.
    let recv_temp = tempfile::tempdir().unwrap();
    let recv_lib = SqliteLibrary::open(recv_temp.path()).unwrap();
    let recv_proj = SqliteSyncProjection::new(recv_lib);
    recv_proj
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: legacy_path.to_string(),
                    bytes: full_map[legacy_path].2.clone(),
                    modified_ms: 2_200,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: renamed_path.to_string(),
                    bytes: renamed_bytes.clone(),
                    modified_ms: 2_300,
                },
            ],
            true,
        )
        .expect("normalized presets apply cleanly on receiving peer");
}

#[test]
fn scripts_and_mcp_zero_fork_sync_round_trip_preserves_device_local_approval_and_rejects_tampering()
{
    use tt_domain::models::script::compute_script_sha256;

    let src_temp = tempfile::tempdir().expect("src tempdir");
    let dst_temp = tempfile::tempdir().expect("dst tempdir");
    let src_lib = SqliteLibrary::open(src_temp.path()).expect("open src sqlite");
    let dst_lib = SqliteLibrary::open(dst_temp.path()).expect("open dst sqlite");
    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    let global_code_v1 = "console.log('hello global v1');";
    let global_sha_v1 = compute_script_sha256(global_code_v1);
    let preset_owner = "My:Preset / 中文 V1";
    let preset_code = "return 42;";
    let preset_sha = compute_script_sha256(preset_code);
    let char_owner = "Seraphina";

    // Seed global script (approved on source), nested preset folder+script with special chars in owner_id,
    // empty seeded character scope (must still sync seeded_at_ms!), and MCP registration+catalog.
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT INTO scripts (
                    scope_kind, owner_id, id, parent_id, is_folder, name, enabled,
                    content, content_sha256, approved_sha256, info, button_enabled,
                    buttons_json, data_json, export_with_json, display_order, updated_at_ms
                 ) VALUES
                    ('global', '', 'g1', NULL, 0, 'Global Helper', 1, ?1, ?2, ?2, 'info', 1, '[{\"name\":\"Run\",\"visible\":true}]', '{\"counter\":1}', '{\"data\":true,\"button\":true}', 0, 5000),
                    ('preset', ?3, 'folder-1', NULL, 1, 'Tools', 1, '', '', NULL, '', 1, '[]', '{}', '{\"data\":true,\"button\":true}', 0, 5100),
                    ('preset', ?3, 'p1', 'folder-1', 0, 'Preset Tool', 1, ?4, ?5, ?5, '', 1, '[]', '{\"k\":\"v\"}', '{\"data\":true,\"button\":true}', 1, 5200)",
                params![global_code_v1, global_sha_v1, preset_owner, preset_code, preset_sha],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed src scripts", e))?;
            tx.execute(
                "INSERT INTO script_scope_seed_state (scope_kind, owner_id, seeded_at_ms)
                 VALUES ('character', ?1, 5300)",
                params![char_owner],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed src seed state", e))?;
            tx.execute(
                "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms)
                 VALUES ('srv-zero-fork', '{\"id\":\"srv-zero-fork\",\"name\":\"ZeroFork\"}', '{\"tools\":[\"search\"]}', 5400)",
                [],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed src mcp", e))?;
            Ok(())
        })
        .expect("seed source db");

    // Restrict include filter strictly to upstream `extensions.store` prefix (`_tauritavern/extension-store/`).
    let ext_store_only = |rel: &str| rel.starts_with("_tauritavern/extension-store/");

    let scanned = src_proj
        .scan_selected_metadata(&ext_store_only, true)
        .expect("scan extensions.store metadata");
    let projected = src_proj
        .project_selected(&ext_store_only, true)
        .expect("project extensions.store");
    assert_eq!(scanned.len(), projected.len());
    // 3 script scopes (global, preset, character) + 2 MCP files (registration + catalog) = 5 files.
    assert_eq!(projected.len(), 5);

    for entry in &scanned {
        let on_demand = src_proj
            .read_projected_file(&entry.relative_path, true)
            .expect("on-demand read")
            .expect("entry exists");
        assert_eq!(on_demand.bytes.len() as u64, entry.size_bytes);
        assert_eq!(on_demand.modified_ms, entry.modified_ms);
        // Never leak source device `approved_sha256` into synced payloads.
        let text = std::str::from_utf8(&on_demand.bytes).expect("utf8 json");
        assert!(
            !text.contains("approvedSha256") && !text.contains("approved_sha256"),
            "sync payload must never contain device-local approval field: {}",
            entry.relative_path
        );
    }

    // Apply onto fresh receiver in reverse order (ensuring MCP catalog before registration works!).
    let mutations: Vec<SyncProjectedMutation> = projected
        .iter()
        .rev()
        .map(|f| SyncProjectedMutation::Upsert {
            relative_path: f.relative_path.clone(),
            bytes: f.bytes.clone(),
            modified_ms: f.modified_ms,
        })
        .collect();
    dst_proj
        .apply_mutations(&mutations, true)
        .expect("apply synced scripts + mcp on receiver");

    let read_approval = |lib: &SqliteLibrary,
                         scope: &str,
                         owner: &str,
                         id: &str|
     -> Option<String> {
        lib.with_read(|conn| {
            conn.query_row(
                "SELECT approved_sha256 FROM scripts WHERE scope_kind = ?1 AND owner_id = ?2 AND id = ?3",
                params![scope, owner, id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read approval", e))
        })
        .unwrap()
        .flatten()
    };

    // Receiver MUST NOT inherit source approvals (`approved_sha256` must be None).
    assert_eq!(read_approval(&dst_lib, "global", "", "g1"), None);
    assert_eq!(read_approval(&dst_lib, "preset", preset_owner, "p1"), None);

    // Character seed-only scope was preserved on receiver.
    let char_seeded: Option<i64> = dst_lib
        .with_read(|conn| {
            conn.query_row(
                "SELECT seeded_at_ms FROM script_scope_seed_state WHERE scope_kind = 'character' AND owner_id = ?1",
                params![char_owner],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read seed", e))
        })
        .unwrap();
    assert_eq!(char_seeded, Some(5300));

    // MCP registration + catalog both landed cleanly.
    let mcp_row: (String, Option<String>) = dst_lib
        .with_read(|conn| {
            conn.query_row(
                "SELECT raw_json, catalog_json FROM mcp_servers WHERE id = 'srv-zero-fork'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read mcp", e))
        })
        .unwrap();
    assert!(mcp_row.0.contains("ZeroFork"));
    assert_eq!(mcp_row.1.as_deref(), Some(r#"{"tools":["search"]}"#));

    // Approve `g1` locally on receiver, then sync a metadata-only update (data changed, code unchanged):
    // local approval MUST be preserved.
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "UPDATE scripts SET approved_sha256 = ?1 WHERE scope_kind = 'global' AND owner_id = '' AND id = 'g1'",
                params![global_sha_v1],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("approve g1", e))?;
            Ok(())
        })
        .unwrap();
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "UPDATE scripts SET data_json = '{\"counter\":2}', updated_at_ms = 6000
                 WHERE scope_kind = 'global' AND owner_id = '' AND id = 'g1'",
                [],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("bump data", e))?;
            Ok(())
        })
        .unwrap();
    let global_v1_meta_update = src_proj
        .read_projected_file(
            "_tauritavern/extension-store/.tauritavern/scripts/global.json",
            true,
        )
        .unwrap()
        .expect("global file");
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: global_v1_meta_update.relative_path,
                bytes: global_v1_meta_update.bytes,
                modified_ms: global_v1_meta_update.modified_ms,
            }],
            true,
        )
        .unwrap();
    assert_eq!(
        read_approval(&dst_lib, "global", "", "g1"),
        Some(global_sha_v1.clone()),
        "metadata-only sync must keep local approval when script content is unchanged"
    );

    // Now change script source code on source and sync: receiver approval MUST be cleared!
    let global_code_v2 = "console.log('changed code v2');";
    let global_sha_v2 = compute_script_sha256(global_code_v2);
    src_lib
        .with_tx(|tx| {
            tx.execute(
                "UPDATE scripts SET content = ?1, content_sha256 = ?2, updated_at_ms = 7000
                 WHERE scope_kind = 'global' AND owner_id = '' AND id = 'g1'",
                params![global_code_v2, global_sha_v2],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("change code", e))?;
            Ok(())
        })
        .unwrap();
    let global_v2 = src_proj
        .read_projected_file(
            "_tauritavern/extension-store/.tauritavern/scripts/global.json",
            true,
        )
        .unwrap()
        .expect("global v2");
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: global_v2.relative_path,
                bytes: global_v2.bytes,
                modified_ms: global_v2.modified_ms,
            }],
            true,
        )
        .unwrap();
    assert_eq!(
        read_approval(&dst_lib, "global", "", "g1"),
        None,
        "code change must invalidate local approval"
    );

    // Tampered ownerId hash mismatch must fail fast without mutating SQLite.
    let preset_path = format!(
        "_tauritavern/extension-store/.tauritavern/scripts/preset/{}.json",
        sha256_hex(preset_owner.as_bytes())
    );
    let tampered = br#"{"version":1,"scopeKind":"preset","ownerId":"DifferentOwner","scripts":[]}"#;
    assert!(matches!(
        dst_proj.apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: preset_path.clone(),
                bytes: tampered.to_vec(),
                modified_ms: 8000,
            }],
            true,
        ),
        Err(DomainError::InvalidData(_))
    ));

    // Mirror delete clears scoped scripts + seed state cleanly.
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: preset_path,
            }],
            true,
        )
        .unwrap();
    let preset_count: i64 = dst_lib
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM scripts WHERE scope_kind = 'preset' AND owner_id = ?1",
                params![preset_owner],
                |r| r.get(0),
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count preset", e))
        })
        .unwrap();
    assert_eq!(preset_count, 0);
}
