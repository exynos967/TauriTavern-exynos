use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use tt_adapter_storage_core::commit_stage::PageGeneration;
use tt_adapter_storage_core::repositories::SqliteChatRepository;
use tt_adapter_storage_core::sqlite::export::export_user_structured_files;
use tt_adapter_storage_core::sqlite::migration::sha256_hex;
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};
use tt_adapter_storage_core::sqlite::{PRESETS_REVISION_WATERMARK_KEY, SqliteLibrary};
use tt_adapter_storage_core::{ALL_PRESET_TYPES, preset_type_db_key};
use tt_domain::errors::DomainError;
use tt_domain::models::persona::Personas;
use tt_domain::models::preset::PresetType;
use tt_domain::models::settings::ChatBackupSettings;
use tt_domain::models::settings::revision::MAX_VARIABLE_PAYLOAD_BYTES;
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

fn read_preset_row(
    lib: &SqliteLibrary,
    preset_type: &PresetType,
    name: &str,
) -> Option<(String, String, i64, i64)> {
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
}

fn count_presets(lib: &SqliteLibrary) -> i64 {
    lib.with_read(|conn| {
        conn.query_row("SELECT COUNT(*) FROM presets", [], |r| r.get(0))
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count presets", e))
    })
    .unwrap()
}

fn read_preset_watermark(lib: &SqliteLibrary) -> Option<i64> {
    lib.get_meta(PRESETS_REVISION_WATERMARK_KEY)
        .unwrap()
        .and_then(|v| v.parse::<i64>().ok())
}

fn apply_single_upsert(
    projection: &SqliteSyncProjection,
    relative_path: &str,
    bytes: &[u8],
    modified_ms: u64,
) -> Result<(), DomainError> {
    projection.apply_mutations(
        &[SyncProjectedMutation::Upsert {
            relative_path: relative_path.to_string(),
            bytes: bytes.to_vec(),
            modified_ms,
        }],
        true,
    )
}

fn apply_single_delete(
    projection: &SqliteSyncProjection,
    relative_path: &str,
) -> Result<(), DomainError> {
    projection.apply_mutations(
        &[SyncProjectedMutation::Delete {
            relative_path: relative_path.to_string(),
        }],
        true,
    )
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
    assert!(projection.owns_sync_path("default-user/movingUI/Layout.json"));
    for invalid in [
        "default-user/OpenAI Settings/nested/Sample.json",
        "default-user/OpenAI Settings/..json",
        "default-user/OpenAI Settings/...json",
        "default-user/OpenAI Settings/foo..bar.json",
        "default-user/OpenAI Settings/   .json",
        "default-user/OpenAI Settings/Sample.txt",
        "default-user/movingUI/nested/Layout.json",
        "default-user/movingUI/Layout.txt",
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

    // 1. Initial upsert inserts rows with monotonic revisions and exact sha256.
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

    assert_eq!(
        read_preset_row(&lib, &PresetType::OpenAI, "Creative"),
        Some((
            String::from_utf8_lossy(openai_v1).into_owned(),
            sha256_hex(openai_v1),
            1,
            10_000,
        ))
    );
    assert_eq!(
        read_preset_row(&lib, &PresetType::Instruct, "Alpaca"),
        Some((
            String::from_utf8_lossy(instruct_v1).into_owned(),
            sha256_hex(instruct_v1),
            3,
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

    // 3. Updating existing preset monotonically advances revision (1 -> 4) and updates sha256 + payload.
    apply_single_upsert(&projection, openai_path, openai_v2, 12_000).unwrap();
    assert_eq!(
        read_preset_row(&lib, &PresetType::OpenAI, "Creative"),
        Some((
            String::from_utf8_lossy(openai_v2).into_owned(),
            sha256_hex(openai_v2),
            4,
            12_000,
        ))
    );

    // Invalid JSON payload fails fast without mutating SQLite.
    assert!(matches!(
        apply_single_upsert(&projection, openai_path, b"{not-json", 12_500),
        Err(DomainError::InvalidData(_))
    ));
    assert_eq!(
        read_preset_row(&lib, &PresetType::OpenAI, "Creative")
            .unwrap()
            .2,
        4
    );

    // 4. Delete removes only the targeted preset while preserving siblings & other types.
    apply_single_delete(&projection, openai_path).unwrap();
    assert_eq!(read_preset_row(&lib, &PresetType::OpenAI, "Creative"), None);
    assert!(read_preset_row(&lib, &PresetType::OpenAI, "【明月青秋】").is_some());
    assert!(read_preset_row(&lib, &PresetType::Instruct, "Alpaca").is_some());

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
fn moving_ui_presets_sync_round_trip_project_scan_and_delete() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let layout_path = "default-user/movingUI/Layout.json";
    assert!(projection.owns_sync_path(layout_path));
    assert!(!projection.owns_sync_path("default-user/movingUI/nested/Layout.json"));
    assert!(!projection.owns_sync_path("default-user/movingUI/Layout.txt"));

    let v1 = br#"{"name":"Layout","movingUIState":{"panel":{"left":12}}}"#;
    let v2 = br#"{"name":"Layout","movingUIState":{"panel":{"left":99}}}"#;

    // 1. Upsert into SQLite `moving_ui_presets`.
    apply_single_upsert(&projection, layout_path, v1, 15_000).unwrap();

    let stored_v1: Option<(String, i64)> = lib
        .with_read(|conn| {
            tt_adapter_storage_core::sqlite::query_optional(
                conn,
                "SELECT raw_json, updated_at_ms FROM moving_ui_presets WHERE name = 'Layout'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
                "read synced moving_ui_preset v1",
            )
        })
        .unwrap();
    assert_eq!(
        stored_v1,
        Some((String::from_utf8_lossy(v1).into_owned(), 15_000))
    );

    // 2. Project & scan metadata + on-demand read match byte-for-byte.
    let projected = projection
        .project_selected(&|rel| rel.starts_with("default-user/movingUI/"), true)
        .unwrap();
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].relative_path, layout_path);
    assert_eq!(projected[0].bytes, v1);
    assert_eq!(projected[0].modified_ms, 15_000);

    let scanned = projection
        .scan_selected_metadata(&|rel| rel.starts_with("default-user/movingUI/"), true)
        .unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].relative_path, layout_path);
    assert_eq!(scanned[0].size_bytes, v1.len() as u64);
    assert_eq!(scanned[0].modified_ms, 15_000);
    let read_back = projection
        .read_projected_file(layout_path, true)
        .unwrap()
        .expect("on-demand read returns movingUI preset");
    assert_eq!(read_back.bytes, v1);

    // 3. Update & reject corrupt JSON without mutating SQLite.
    apply_single_upsert(&projection, layout_path, v2, 16_000).unwrap();
    assert!(matches!(
        apply_single_upsert(&projection, layout_path, b"{corrupt", 16_500),
        Err(DomainError::InvalidData(_))
    ));
    let projected_v2 = projection
        .project_selected(&|rel| rel.starts_with("default-user/movingUI/"), true)
        .unwrap();
    assert_eq!(projected_v2.len(), 1);
    assert_eq!(projected_v2[0].bytes, v2);
    assert_eq!(projected_v2[0].modified_ms, 16_000);

    // 4. Delete removes row from SQLite and projection.
    apply_single_delete(&projection, layout_path).unwrap();
    assert!(
        projection
            .project_selected(&|rel| rel.starts_with("default-user/movingUI/"), true)
            .unwrap()
            .is_empty()
    );
    let count: i64 = lib
        .with_read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM moving_ui_presets", [], |r| r.get(0))
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count movingUI", e))
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn preset_sync_rejects_conflicting_body_name_and_non_object_payloads_without_mutating_sqlite() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let alpha_path = "default-user/OpenAI Settings/Alpha.json";

    // Conflicting JSON body `"name": "Beta"` for path `Alpha.json` must fail fast and leave SQLite untouched.
    let err = apply_single_upsert(
        &projection,
        alpha_path,
        br#"{"name":"Beta","temperature":0.9}"#,
        1_000,
    )
    .expect_err("conflicting preset body name must fail fast");
    assert!(matches!(err, DomainError::InvalidData(_)));
    assert!(
        err.to_string().contains("Beta") && err.to_string().contains("Alpha"),
        "error message should describe conflicting names: {err}"
    );
    assert_eq!(count_presets(&lib), 0);

    // Whitespace-padded JSON body `"name": " Alpha "` for path `Alpha.json` must also fail fast
    // without mutating SQLite (symmetric raw-string comparison for non-empty names).
    let err = apply_single_upsert(
        &projection,
        alpha_path,
        br#"{"name":" Alpha ","temperature":0.95}"#,
        1_050,
    )
    .expect_err("whitespace-mismatched preset body name must fail fast");
    assert!(matches!(err, DomainError::InvalidData(_)));
    assert_eq!(count_presets(&lib), 0);

    // Non-object JSON payload must also fail fast and leave SQLite untouched.
    let err = apply_single_upsert(&projection, alpha_path, b"[1, 2, 3]", 1_100)
        .expect_err("non-object preset JSON must fail fast");
    assert!(matches!(err, DomainError::InvalidData(_)));
    assert_eq!(count_presets(&lib), 0);

    // Exact whitespace-padded match (`" Alpha "` path + `" Alpha "` body) must succeed and project identically.
    let padded_path = "default-user/OpenAI Settings/ Alpha .json";
    let padded_bytes = br#"{"name":" Alpha ","temperature":0.85}"#;
    apply_single_upsert(&projection, padded_path, padded_bytes, 1_500)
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
    assert_eq!(count_presets(&lib), 1);

    // Clean up padded row so subsequent single-row projection assertions check `Alpha.json` cleanly.
    apply_single_delete(&projection, padded_path).unwrap();
    assert_eq!(count_presets(&lib), 0);

    // Omitted `"name"`, empty/whitespace `"name"`, and matching `"name"` succeed without mutating bytes.
    for (bytes, ts) in [
        (br#"{"temperature":0.5}"#.as_slice(), 2_000u64),
        (br#"{"name":"   ","temperature":0.6}"#.as_slice(), 2_100u64),
        (
            br#"{"name":"Alpha","temperature":0.7}"#.as_slice(),
            2_200u64,
        ),
    ] {
        apply_single_upsert(&projection, alpha_path, bytes, ts).unwrap();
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
    assert_eq!(count_presets(&lib), 1);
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

#[test]
fn legacy_api_id_preset_upsert_deduplicates_delete_prevents_resurrection_and_export_passes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    // Seed legacy API-ID preset rows (`kobold`, `koboldhorde`, `openai`) plus a colliding pair.
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
             VALUES
                ('kobold', 'SharedKobold', '{\"name\":\"SharedKobold\",\"temp\":0.4}', 'h1', 7, 1000),
                ('koboldhorde', 'SharedKobold', '{\"name\":\"SharedKobold\",\"temp\":0.6}', 'h2', 9, 1100),
                ('openai', 'LegacyOpenAI', '{\"name\":\"LegacyOpenAI\",\"temperature\":0.7}', 'h3', 12, 1200),
                ('openai', 'BothOpenAI', '{\"name\":\"BothOpenAI\",\"temperature\":0.5}', 'h4', 15, 1300),
                ('OpenAI Settings', 'BothOpenAI', '{\"name\":\"BothOpenAI\",\"temperature\":0.8}', 'h5', 4, 1400)",
            [],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed legacy presets", e))?;
        Ok(())
    })
    .unwrap();

    // 1. Upsert canonical Kobold preset: removes both legacy aliases (`kobold`, `koboldhorde`)
    //    and advances revision monotonically above max legacy revision (9 -> 10).
    let kobold_path = "default-user/KoboldAI Settings/SharedKobold.json";
    let kobold_v2 = br#"{"name":"SharedKobold","temp":0.95}"#;
    apply_single_upsert(&projection, kobold_path, kobold_v2, 2_000).unwrap();

    let kobold_rows: Vec<(String, i64)> = lib
        .with_read(|conn| {
            let mut stmt = conn
                .prepare("SELECT preset_type, revision FROM presets WHERE name = 'SharedKobold' ORDER BY preset_type ASC")
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("prep kobold", e))?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("query kobold", e))?
                .collect::<Result<_, _>>()
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read kobold", e))
        })
        .unwrap();
    assert_eq!(kobold_rows, vec![("KoboldAI Settings".to_string(), 10)]);
    assert_eq!(read_preset_watermark(&lib), Some(10));

    // 2. Delete both `LegacyOpenAI` (legacy-only) and `BothOpenAI` (legacy + canonical):
    //    all alias rows must be removed, watermark must advance to >= 15, and neither resurrects.
    let legacy_openai_path = "default-user/OpenAI Settings/LegacyOpenAI.json";
    let both_openai_path = "default-user/OpenAI Settings/BothOpenAI.json";
    projection
        .apply_mutations(
            &[
                SyncProjectedMutation::Delete {
                    relative_path: legacy_openai_path.to_string(),
                },
                SyncProjectedMutation::Delete {
                    relative_path: both_openai_path.to_string(),
                },
            ],
            true,
        )
        .unwrap();
    assert_eq!(count_presets(&lib), 1);
    assert_eq!(read_preset_watermark(&lib), Some(15));

    let projected_openai = projection
        .project_selected(
            &|rel| rel.starts_with("default-user/OpenAI Settings/"),
            true,
        )
        .unwrap();
    assert!(
        projected_openai.is_empty(),
        "deleted legacy API-ID presets must not resurrect during projection"
    );

    // 3. Structured export passes without `duplicate logical preset identity`.
    let exported =
        export_user_structured_files(&lib, temp.path(), false, |_| Ok(Personas::default()))
            .expect("structured export must pass after legacy preset deduplication");
    assert!(
        exported
            .iter()
            .any(|(path, _)| path == "KoboldAI Settings/SharedKobold.json")
    );

    // 4. Re-creating `LegacyOpenAI` after delete receives revision > 15 (monotonic watermark).
    let recreated = br#"{"name":"LegacyOpenAI","temperature":1.1}"#;
    apply_single_upsert(&projection, legacy_openai_path, recreated, 3_000).unwrap();
    assert_eq!(
        read_preset_row(&lib, &PresetType::OpenAI, "LegacyOpenAI"),
        Some((
            String::from_utf8_lossy(recreated).into_owned(),
            sha256_hex(recreated),
            16,
            3_000,
        ))
    );
    assert_eq!(read_preset_watermark(&lib), Some(16));
    export_user_structured_files(&lib, temp.path(), false, |_| Ok(Personas::default()))
        .expect("structured export remains clean after recreate");
}

#[test]
fn scripts_sync_edge_cases_validation_tree_seed_clearing_owner_normalization_and_path_guards() {
    use tt_domain::models::script::compute_script_sha256;

    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let valid_hash = sha256_hex(b"OwnerOne");
    let global_path = "_tauritavern/extension-store/.tauritavern/scripts/global.json";
    let preset_path =
        format!("_tauritavern/extension-store/.tauritavern/scripts/preset/{valid_hash}.json");
    let char_path =
        format!("_tauritavern/extension-store/.tauritavern/scripts/character/{valid_hash}.json");

    // 1. `owns_sync_path` accepts valid 64-char lowercase hex and rejects uppercase / bad lengths / non-hex.
    assert!(projection.owns_sync_path(global_path));
    assert!(projection.owns_sync_path(&preset_path));
    assert!(projection.owns_sync_path(&char_path));
    for invalid in [
        format!(
            "_tauritavern/extension-store/.tauritavern/scripts/preset/{}.json",
            valid_hash.to_uppercase()
        ),
        format!(
            "_tauritavern/extension-store/.tauritavern/scripts/character/{}.json",
            &valid_hash[..63]
        ),
        format!(
            "_tauritavern/extension-store/.tauritavern/scripts/preset/{}0.json",
            valid_hash
        ),
        format!(
            "_tauritavern/extension-store/.tauritavern/scripts/character/{}g.json",
            &valid_hash[..63]
        ),
        "_tauritavern/extension-store/.tauritavern/scripts/preset/.json".to_string(),
        format!(
            "_tauritavern/extension-store/.tauritavern/scripts/preset/nested/{valid_hash}.json"
        ),
    ] {
        assert!(
            !projection.owns_sync_path(&invalid),
            "expected owns_sync_path false for {invalid}"
        );
    }

    // 2. Protocol header validation: bad version, scope mismatch, global non-empty ownerId,
    //    and empty ownerId for preset/character.
    let bad_headers: Vec<(&str, serde_json::Value)> = vec![
        (
            global_path,
            serde_json::json!({ "version": 2, "scopeKind": "global", "ownerId": "", "scripts": [] }),
        ),
        (
            global_path,
            serde_json::json!({ "version": 1, "scopeKind": "preset", "ownerId": "", "scripts": [] }),
        ),
        (
            global_path,
            serde_json::json!({ "version": 1, "scopeKind": "global", "ownerId": "forbidden", "scripts": [] }),
        ),
        (
            &preset_path,
            serde_json::json!({ "version": 1, "scopeKind": "character", "ownerId": "OwnerOne", "scripts": [] }),
        ),
        (
            &preset_path,
            serde_json::json!({ "version": 1, "scopeKind": "preset", "ownerId": "   ", "scripts": [] }),
        ),
        (
            &char_path,
            serde_json::json!({ "version": 1, "scopeKind": "character", "ownerId": "", "scripts": [] }),
        ),
    ];
    for (path, body) in bad_headers {
        let bytes = serde_json::to_vec(&body).unwrap();
        assert!(
            matches!(
                apply_single_upsert(&projection, path, &bytes, 1_000),
                Err(DomainError::InvalidData(_))
            ),
            "expected InvalidData for header payload {body} on {path}"
        );
    }

    // 3. Oversized variable payload rejection (> MAX_VARIABLE_PAYLOAD_BYTES).
    let oversized_doc = serde_json::json!({
        "version": 1,
        "scopeKind": "global",
        "ownerId": "",
        "scripts": [{
            "id": "too-big",
            "name": "Huge Vars",
            "content": "1;",
            "data": { "blob": "x".repeat(MAX_VARIABLE_PAYLOAD_BYTES + 64) }
        }]
    });
    assert!(matches!(
        apply_single_upsert(
            &projection,
            global_path,
            &serde_json::to_vec(&oversized_doc).unwrap(),
            1_100
        ),
        Err(DomainError::InvalidData(_))
    ));

    // 4. Invalid script trees: cycle, self-parent, missing parent, non-folder parent, duplicate id.
    let invalid_trees = vec![
        serde_json::json!([
            { "id": "f1", "parentId": "f2", "isFolder": true, "name": "F1" },
            { "id": "f2", "parentId": "f1", "isFolder": true, "name": "F2" }
        ]),
        serde_json::json!([
            { "id": "f1", "parentId": "f1", "isFolder": true, "name": "Self" }
        ]),
        serde_json::json!([
            { "id": "s1", "parentId": "missing-folder", "isFolder": false, "name": "Orphan" }
        ]),
        serde_json::json!([
            { "id": "s1", "isFolder": false, "name": "Leaf" },
            { "id": "s2", "parentId": "s1", "isFolder": false, "name": "ChildOfLeaf" }
        ]),
        serde_json::json!([
            { "id": "dup", "isFolder": false, "name": "First" },
            { "id": "dup", "isFolder": false, "name": "Second" }
        ]),
    ];
    for scripts in invalid_trees {
        let body = serde_json::json!({
            "version": 1,
            "scopeKind": "global",
            "ownerId": "",
            "scripts": scripts,
        });
        assert!(
            matches!(
                apply_single_upsert(
                    &projection,
                    global_path,
                    &serde_json::to_vec(&body).unwrap(),
                    1_200
                ),
                Err(DomainError::InvalidData(_))
            ),
            "expected InvalidData for invalid script tree {body}"
        );
    }

    // 5. `script_scope_seed_state` clearing (`seededAtMs: null`) and full Delete of `character` & `global`.
    let char_seeded_doc = serde_json::json!({
        "version": 1,
        "scopeKind": "character",
        "ownerId": "OwnerOne",
        "seededAtMs": 5000,
        "scripts": [{ "id": "c1", "name": "CharScript", "content": "console.log(1);" }]
    });
    let global_seeded_doc = serde_json::json!({
        "version": 1,
        "scopeKind": "global",
        "ownerId": "",
        "seededAtMs": 4000,
        "scripts": [{ "id": "g1", "name": "GlobalScript", "content": "console.log(2);" }]
    });
    apply_single_upsert(
        &projection,
        &char_path,
        &serde_json::to_vec(&char_seeded_doc).unwrap(),
        5_000,
    )
    .unwrap();
    apply_single_upsert(
        &projection,
        global_path,
        &serde_json::to_vec(&global_seeded_doc).unwrap(),
        4_000,
    )
    .unwrap();

    let count_scope_rows = |scope: &str| -> (i64, i64) {
        lib.with_read(|conn| {
            let scripts: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM scripts WHERE scope_kind = ?1",
                    [scope],
                    |r| r.get(0),
                )
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("cnt scripts", e))?;
            let seeds: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM script_scope_seed_state WHERE scope_kind = ?1",
                    [scope],
                    |r| r.get(0),
                )
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("cnt seeds", e))?;
            Ok((scripts, seeds))
        })
        .unwrap()
    };
    assert_eq!(count_scope_rows("character"), (1, 1));
    assert_eq!(count_scope_rows("global"), (1, 1));

    // Upserting `seededAtMs: null` clears `script_scope_seed_state` while keeping scripts intact.
    let char_unseeded_doc = serde_json::json!({
        "version": 1,
        "scopeKind": "character",
        "ownerId": "OwnerOne",
        "seededAtMs": null,
        "scripts": [{ "id": "c1", "name": "CharScript", "content": "console.log(1);" }]
    });
    apply_single_upsert(
        &projection,
        &char_path,
        &serde_json::to_vec(&char_unseeded_doc).unwrap(),
        5_500,
    )
    .unwrap();
    assert_eq!(count_scope_rows("character"), (1, 0));

    // Re-seed character then delete both `character` and `global`: removes both tables cleanly.
    apply_single_upsert(
        &projection,
        &char_path,
        &serde_json::to_vec(&char_seeded_doc).unwrap(),
        5_600,
    )
    .unwrap();
    assert_eq!(count_scope_rows("character"), (1, 1));
    projection
        .apply_mutations(
            &[
                SyncProjectedMutation::Delete {
                    relative_path: char_path,
                },
                SyncProjectedMutation::Delete {
                    relative_path: global_path.to_string(),
                },
            ],
            true,
        )
        .unwrap();
    assert_eq!(count_scope_rows("character"), (0, 0));
    assert_eq!(count_scope_rows("global"), (0, 0));

    // 6. Owner normalization consistency: rows whose stored `owner_id` had surrounding whitespace
    //    must project/read identically under normalized hash, heal on upsert without leaving
    //    orphaned duplicates, and delete completely.
    let padded_preset_code = "return 'padded';";
    let padded_preset_sha = compute_script_sha256(padded_preset_code);
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO scripts (
                scope_kind, owner_id, id, name, content, content_sha256,
                approved_sha256, updated_at_ms
             ) VALUES
                ('preset', '  PaddedPreset  ', 'p1', 'Padded', ?1, ?2, ?2, 6000),
                ('character', '  PaddedChar  ', 'c1', 'PaddedC', '1;', 'h', NULL, 6100)",
            params![padded_preset_code, padded_preset_sha],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed padded scripts", e))?;
        tx.execute(
            "INSERT INTO script_scope_seed_state (scope_kind, owner_id, seeded_at_ms)
             VALUES ('preset', '  PaddedPreset  ', 6000), ('character', '  PaddedChar  ', 6100)",
            [],
        )
        .map_err(|e| {
            tt_adapter_storage_core::sqlite::map_sqlite_error("seed padded seed_state", e)
        })?;
        Ok(())
    })
    .unwrap();

    let norm_preset_path = format!(
        "_tauritavern/extension-store/.tauritavern/scripts/preset/{}.json",
        sha256_hex(b"PaddedPreset")
    );
    let norm_char_path = format!(
        "_tauritavern/extension-store/.tauritavern/scripts/character/{}.json",
        sha256_hex(b"PaddedChar")
    );

    let projected = projection
        .project_selected(&|rel| rel.contains("/scripts/"), true)
        .unwrap();
    let scanned = projection
        .scan_selected_metadata(&|rel| rel.contains("/scripts/"), true)
        .unwrap();
    assert_eq!(projected.len(), 2);
    assert_eq!(scanned.len(), 2);
    for expected_path in [&norm_preset_path, &norm_char_path] {
        let proj_file = projected
            .iter()
            .find(|f| f.relative_path == *expected_path)
            .expect("projected normalized owner path");
        let on_demand = projection
            .read_projected_file(expected_path, true)
            .unwrap()
            .expect("on-demand read for normalized owner path");
        assert_eq!(on_demand.bytes, proj_file.bytes);
        let parsed: serde_json::Value = serde_json::from_slice(&on_demand.bytes).unwrap();
        assert_eq!(
            parsed["ownerId"].as_str().unwrap().trim(),
            parsed["ownerId"].as_str().unwrap()
        );
    }

    // Upsert canonical `"PaddedPreset"` with same content -> replaces padded row, keeps approval, no orphan!
    let updated_preset_doc = serde_json::json!({
        "version": 1,
        "scopeKind": "preset",
        "ownerId": "PaddedPreset",
        "seededAtMs": 6200,
        "scripts": [{
            "id": "p1",
            "name": "Padded Updated",
            "content": padded_preset_code
        }]
    });
    apply_single_upsert(
        &projection,
        &norm_preset_path,
        &serde_json::to_vec(&updated_preset_doc).unwrap(),
        6_200,
    )
    .unwrap();
    let preset_owners_after: Vec<(String, Option<String>)> = lib
        .with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT owner_id, approved_sha256 FROM scripts WHERE scope_kind = 'preset'",
                )
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("prep", e))?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("query", e))?
                .collect::<Result<_, _>>()
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("collect", e))
        })
        .unwrap();
    assert_eq!(
        preset_owners_after,
        vec![("PaddedPreset".to_string(), Some(padded_preset_sha))]
    );
    let preset_seed_owners_after: Vec<String> = lib
        .with_read(|conn| {
            let mut stmt = conn
                .prepare("SELECT owner_id FROM script_scope_seed_state WHERE scope_kind = 'preset'")
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("prep", e))?;
            stmt.query_map([], |r| r.get(0))
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("query", e))?
                .collect::<Result<_, _>>()
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("collect", e))
        })
        .unwrap();
    assert_eq!(preset_seed_owners_after, vec!["PaddedPreset".to_string()]);

    // Delete `"PaddedChar"` via normalized hash -> removes whitespace-padded rows in both tables!
    apply_single_delete(&projection, &norm_char_path).unwrap();
    assert_eq!(count_scope_rows("character"), (0, 0));
}

#[test]
fn mcp_canonical_vs_legacy_fallback_deduped_projection_and_coalescing_precedence() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let canon_reg = "_tauritavern/extension-store/.tauritavern/mcp/registrations/srv1.json";
    let canon_cat = "_tauritavern/extension-store/.tauritavern/mcp/catalogs/srv1.json";
    let legacy_reg = "_tauritavern/mcp/registrations/srv1.json";
    let legacy_cat = "_tauritavern/mcp/catalogs/srv1.json";

    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms)
             VALUES ('srv1', '{\"id\":\"srv1\",\"src\":\"initial\"}', '{\"tools\":[\"init\"]}', 1000)",
            [],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed mcp", e))?;
        Ok(())
    })
    .unwrap();

    // 1. When both prefixes are included, projection & metadata scan emit ONLY canonical zero-fork paths (deduped).
    let projected_all = projection
        .project_selected(&|rel| rel.contains("/mcp/"), true)
        .unwrap();
    let scanned_all = projection
        .scan_selected_metadata(&|rel| rel.contains("/mcp/"), true)
        .unwrap();
    let projected_paths: Vec<&str> = projected_all
        .iter()
        .map(|f| f.relative_path.as_str())
        .collect();
    assert_eq!(projected_paths, vec![canon_reg, canon_cat]);
    assert_eq!(scanned_all.len(), 2);

    // 2. When only legacy `_tauritavern/mcp/` is selected, projection & scan fall back to legacy prefix.
    let projected_legacy = projection
        .project_selected(&|rel| rel.starts_with("_tauritavern/mcp/"), true)
        .unwrap();
    let legacy_paths: Vec<&str> = projected_legacy
        .iter()
        .map(|f| f.relative_path.as_str())
        .collect();
    assert_eq!(legacy_paths, vec![legacy_reg, legacy_cat]);

    // 3. On-demand reads work for both canonical and legacy paths.
    let read_canon_reg = projection
        .read_projected_file(canon_reg, true)
        .unwrap()
        .unwrap();
    let read_legacy_reg = projection
        .read_projected_file(legacy_reg, true)
        .unwrap()
        .unwrap();
    assert_eq!(read_canon_reg.bytes, read_legacy_reg.bytes);
    let read_canon_cat = projection
        .read_projected_file(canon_cat, true)
        .unwrap()
        .unwrap();
    let read_legacy_cat = projection
        .read_projected_file(legacy_cat, true)
        .unwrap()
        .unwrap();
    assert_eq!(read_canon_cat.bytes, read_legacy_cat.bytes);

    let read_mcp = || -> Option<(String, Option<String>)> {
        lib.with_read(|conn| {
            conn.query_row(
                "SELECT raw_json, catalog_json FROM mcp_servers WHERE id = 'srv1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read mcp", e))
        })
        .unwrap()
    };

    // 4. `Upsert(canonical) + Delete(legacy)` (in either order) preserves canonical record.
    let reg_v2 = br#"{"id":"srv1","src":"canon-survives-delete"}"#;
    let cat_v2 = br#"{"tools":["canon-tool"]}"#;
    projection
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: canon_reg.to_string(),
                    bytes: reg_v2.to_vec(),
                    modified_ms: 2_000,
                },
                SyncProjectedMutation::Delete {
                    relative_path: legacy_reg.to_string(),
                },
                SyncProjectedMutation::Delete {
                    relative_path: legacy_cat.to_string(),
                },
                SyncProjectedMutation::Upsert {
                    relative_path: canon_cat.to_string(),
                    bytes: cat_v2.to_vec(),
                    modified_ms: 2_000,
                },
            ],
            true,
        )
        .unwrap();
    assert_eq!(
        read_mcp(),
        Some((
            String::from_utf8_lossy(reg_v2).into_owned(),
            Some(String::from_utf8_lossy(cat_v2).into_owned()),
        ))
    );

    // 5. Equal-timestamp `Upsert` prefers canonical zero-fork path over legacy regardless of batch order.
    let canon_reg_eq = br#"{"id":"srv1","src":"canonical-tie-winner"}"#;
    let legacy_reg_eq = br#"{"id":"srv1","src":"legacy-tie-loser"}"#;
    let canon_cat_eq = br#"{"tools":["canonical-cat-winner"]}"#;
    let legacy_cat_eq = br#"{"tools":["legacy-cat-loser"]}"#;
    for batch in [
        // Canonical first, legacy second (later batch idx!) — canonical MUST still win.
        vec![
            SyncProjectedMutation::Upsert {
                relative_path: canon_reg.to_string(),
                bytes: canon_reg_eq.to_vec(),
                modified_ms: 5_000,
            },
            SyncProjectedMutation::Upsert {
                relative_path: legacy_reg.to_string(),
                bytes: legacy_reg_eq.to_vec(),
                modified_ms: 5_000,
            },
            SyncProjectedMutation::Upsert {
                relative_path: canon_cat.to_string(),
                bytes: canon_cat_eq.to_vec(),
                modified_ms: 5_000,
            },
            SyncProjectedMutation::Upsert {
                relative_path: legacy_cat.to_string(),
                bytes: legacy_cat_eq.to_vec(),
                modified_ms: 5_000,
            },
        ],
        // Legacy first, canonical second — canonical wins.
        vec![
            SyncProjectedMutation::Upsert {
                relative_path: legacy_reg.to_string(),
                bytes: legacy_reg_eq.to_vec(),
                modified_ms: 5_000,
            },
            SyncProjectedMutation::Upsert {
                relative_path: canon_reg.to_string(),
                bytes: canon_reg_eq.to_vec(),
                modified_ms: 5_000,
            },
            SyncProjectedMutation::Upsert {
                relative_path: legacy_cat.to_string(),
                bytes: legacy_cat_eq.to_vec(),
                modified_ms: 5_000,
            },
            SyncProjectedMutation::Upsert {
                relative_path: canon_cat.to_string(),
                bytes: canon_cat_eq.to_vec(),
                modified_ms: 5_000,
            },
        ],
    ] {
        projection.apply_mutations(&batch, true).unwrap();
        assert_eq!(
            read_mcp(),
            Some((
                String::from_utf8_lossy(canon_reg_eq).into_owned(),
                Some(String::from_utf8_lossy(canon_cat_eq).into_owned()),
            ))
        );
    }

    // 6. Strictly newer timestamp still takes precedence regardless of prefix.
    let legacy_newer = br#"{"id":"srv1","src":"legacy-newer-mtime"}"#;
    projection
        .apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: canon_reg.to_string(),
                    bytes: canon_reg_eq.to_vec(),
                    modified_ms: 5_000,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: legacy_reg.to_string(),
                    bytes: legacy_newer.to_vec(),
                    modified_ms: 6_000,
                },
            ],
            true,
        )
        .unwrap();
    assert_eq!(
        read_mcp().map(|(raw, _)| raw),
        Some(String::from_utf8_lossy(legacy_newer).into_owned())
    );
}

#[test]
fn agent_runs_projects_only_chat_scoped_terminal_statuses_across_full_enum() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let projection = SqliteSyncProjection::new(Arc::clone(&lib));

    let included_cases = [
        ("run-completed", "chat", "completed"),
        ("run-partial", "chat", "partial_success"),
        ("run-cancelled", "chat", "cancelled"),
        ("run-failed", "chat", "failed"),
    ];
    let excluded_cases = [
        ("run-running", "chat", "running"),
        ("run-pending", "chat", "pending"),
        ("run-session", "session", "completed"),
    ];

    lib.with_tx(|tx| {
        for (idx, (run_id, scope_kind, status)) in included_cases
            .iter()
            .chain(excluded_cases.iter())
            .enumerate()
        {
            let raw = serde_json::json!({
                "id": run_id,
                "workspaceId": "ws-enum",
                "status": status,
            })
            .to_string();
            let ts = 1_000 + (idx as i64) * 100;
            tx.execute(
                "INSERT INTO agent_runs (run_id, scope_kind, scope_id, status, created_at_ms, updated_at_ms, raw_json)
                 VALUES (?1, ?2, 'ws-enum', ?3, ?4, ?4, ?5)",
                params![run_id, scope_kind, status, ts, raw],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed run enum", e))?;
            tx.execute(
                "INSERT INTO agent_run_events (run_id, seq, raw_json) VALUES (?1, 1, '{\"seq\":1}')",
                [run_id],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed run event", e))?;
        }
        Ok(())
    })
    .unwrap();

    let projected: BTreeMap<String, Vec<u8>> = projection
        .project_selected(
            &|rel| rel.starts_with("_tauritavern/agent-workspaces/"),
            true,
        )
        .unwrap()
        .into_iter()
        .map(|f| (f.relative_path, f.bytes))
        .collect();
    let scanned: BTreeMap<String, u64> = projection
        .scan_selected_metadata(
            &|rel| rel.starts_with("_tauritavern/agent-workspaces/"),
            true,
        )
        .unwrap()
        .into_iter()
        .map(|e| (e.relative_path, e.size_bytes))
        .collect();
    assert_eq!(projected.len(), scanned.len());

    for (run_id, _, _) in included_cases {
        for path in [
            format!("_tauritavern/agent-workspaces/chats/ws-enum/runs/{run_id}/run.json"),
            format!("_tauritavern/agent-workspaces/chats/ws-enum/runs/{run_id}/events.jsonl"),
            format!("_tauritavern/agent-workspaces/index/runs/{run_id}.json"),
        ] {
            assert!(
                projected.contains_key(&path),
                "terminal chat run `{run_id}` must project `{path}`"
            );
            assert!(
                projection
                    .read_projected_file(&path, true)
                    .unwrap()
                    .is_some(),
                "terminal chat run `{run_id}` must be readable on demand at `{path}`"
            );
        }
    }

    for (run_id, _, _) in excluded_cases {
        for path in [
            format!("_tauritavern/agent-workspaces/chats/ws-enum/runs/{run_id}/run.json"),
            format!("_tauritavern/agent-workspaces/chats/ws-enum/runs/{run_id}/events.jsonl"),
            format!("_tauritavern/agent-workspaces/index/runs/{run_id}.json"),
        ] {
            assert!(
                !projected.contains_key(&path),
                "non-terminal or session run `{run_id}` must NOT project `{path}`"
            );
            assert!(
                projection
                    .read_projected_file(&path, true)
                    .unwrap()
                    .is_none(),
                "non-terminal or session run `{run_id}` must NOT be readable on demand at `{path}`"
            );
        }
    }
}

#[test]
fn decoupled_global_variables_sync_roundtrip_preserves_settings_json_wire_format() {
    use tt_adapter_storage_core::SqliteSettingsRepository;
    use tt_domain::models::settings::revision::GlobalVariablesUpdate;

    let src_dir = tempfile::tempdir().expect("src tempdir");
    let dst_dir = tempfile::tempdir().expect("dst tempdir");
    let src_lib = SqliteLibrary::open(src_dir.path()).expect("open src sqlite");
    let dst_lib = SqliteLibrary::open(dst_dir.path()).expect("open dst sqlite");
    let src_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    // Seed clean core section + decoupled `global_variables_v1` on source node.
    src_lib
        .with_tx(|tx| {
            let core = r#"{"extension_settings":{"other":"keep"}}"#;
            tx.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('core', ?1, ?2, 1000)",
                params![core, sha256_hex(core.as_bytes())],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed core", e))?;
            let mut vars = serde_json::Map::new();
            vars.insert("world_day".to_string(), serde_json::json!(42));
            SqliteSettingsRepository::write_global_variables_in_tx(
                tx,
                GlobalVariablesUpdate::ReplaceAll(vars),
                2500,
            )?;
            Ok(())
        })
        .unwrap();

    // `project_selected`, `scan_selected_metadata`, and `read_projected_file` agree byte-for-byte
    // and report `max(core_ts, globals_ts) == 2500`.
    let projected = src_proj
        .project_selected(&|rel| rel == "default-user/settings.json", true)
        .unwrap();
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].modified_ms, 2500);
    let scanned = src_proj
        .scan_selected_metadata(&|rel| rel == "default-user/settings.json", true)
        .unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].size_bytes, projected[0].bytes.len() as u64);
    assert_eq!(scanned[0].modified_ms, 2500);
    let read_on_demand = src_proj
        .read_projected_file("default-user/settings.json", true)
        .unwrap()
        .expect("on-demand read");
    assert_eq!(read_on_demand.bytes, projected[0].bytes);
    assert_eq!(read_on_demand.modified_ms, 2500);

    let wire: serde_json::Value = serde_json::from_slice(&projected[0].bytes).unwrap();
    assert_eq!(wire["extension_settings"]["other"], "keep");
    assert_eq!(
        wire["extension_settings"]["variables"]["global"]["world_day"],
        42
    );

    // Applying synced `default-user/settings.json` onto destination node decouples `variables.global`
    // into `native_settings['global_variables_v1']` while stripping it from `settings_sections.core`.
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/settings.json".to_string(),
                bytes: projected[0].bytes.clone(),
                modified_ms: projected[0].modified_ms,
            }],
            true,
        )
        .unwrap();

    let (dst_core_raw, dst_globals) = dst_lib
        .with_read(|conn| {
            let core: String = conn
                .query_row(
                    "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| {
                    tt_adapter_storage_core::sqlite::map_sqlite_error("read dst core", e)
                })?;
            let globals = SqliteSettingsRepository::read_global_variables_on_conn(conn)?;
            Ok((core, globals))
        })
        .unwrap();
    let dst_core_val: serde_json::Value = serde_json::from_str(&dst_core_raw).unwrap();
    assert!(
        dst_core_val
            .pointer("/extension_settings/variables/global")
            .is_none(),
        "destination settings_sections.core must strip synced variables.global"
    );
    assert_eq!(dst_core_val["extension_settings"]["other"], "keep");
    assert_eq!(dst_globals.get("world_day"), Some(&serde_json::json!(42)));
}

#[test]
fn c2_r1_11_sync_projects_legacy_template_globals_and_applies_all_three_core_overwrite_semantics() {
    use tt_adapter_storage_core::SqliteSettingsRepository;

    // Part A: Pre-lazy-migration `template_global_vars` (without reading settings first!)
    // MUST be included in `project_selected`, `scan_selected_metadata`, and `read_projected_file`.
    let legacy_dir = tempfile::tempdir().expect("legacy tempdir");
    let legacy_lib = SqliteLibrary::open(legacy_dir.path()).expect("open legacy sqlite");
    let legacy_proj = SqliteSyncProjection::new(Arc::clone(&legacy_lib));

    legacy_lib
        .with_tx(|tx| {
            let core = r#"{"extension_settings":{"other":"keep","variables":{"global":{}}}}"#;
            tx.execute(
                "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                 VALUES ('core', ?1, ?2, 1000)",
                params![core, sha256_hex(core.as_bytes())],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed legacy core", e))?;
            tx.execute(
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES ('template_global_vars', '{\"legacy_var\":\"preserved\",\"a.b\":5}', 3200)",
                [],
            )
            .map_err(|e| {
                tt_adapter_storage_core::sqlite::map_sqlite_error("seed template_global_vars", e)
            })?;
            Ok(())
        })
        .unwrap();

    let projected = legacy_proj
        .project_selected(&|rel| rel == "default-user/settings.json", true)
        .unwrap();
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].modified_ms, 3200);
    let scanned = legacy_proj
        .scan_selected_metadata(&|rel| rel == "default-user/settings.json", true)
        .unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].size_bytes, projected[0].bytes.len() as u64);
    assert_eq!(scanned[0].modified_ms, 3200);
    let on_demand = legacy_proj
        .read_projected_file("default-user/settings.json", true)
        .unwrap()
        .expect("on-demand legacy settings.json");
    assert_eq!(on_demand.bytes, projected[0].bytes);
    assert_eq!(on_demand.modified_ms, 3200);

    let wire: serde_json::Value = serde_json::from_slice(&projected[0].bytes).unwrap();
    assert_eq!(wire["extension_settings"]["other"], "keep");
    assert_eq!(
        wire["extension_settings"]["variables"]["global"]["legacy_var"],
        "preserved"
    );
    assert_eq!(wire["extension_settings"]["variables"]["global"]["a.b"], 5);

    // Part B: Verify `apply_upsert_in_tx` for `default-user/settings.json` across ALL 3 remote shapes:
    // (1) non-empty `variables.global`, (2) explicit empty `{}`, (3) missing `variables.global` field.
    let dst_dir = tempfile::tempdir().expect("dst tempdir");
    let dst_lib = SqliteLibrary::open(dst_dir.path()).expect("open dst sqlite");
    let dst_proj = SqliteSyncProjection::new(Arc::clone(&dst_lib));

    let read_dst_state = || -> (serde_json::Value, serde_json::Map<String, serde_json::Value>, bool) {
        dst_lib
            .with_read(|conn| {
                let core_raw: String = conn
                    .query_row(
                        "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read core", e))?;
                let globals = SqliteSettingsRepository::read_global_variables_on_conn(conn)?;
                let has_legacy: bool = conn
                    .query_row(
                        "SELECT 1 FROM native_settings WHERE key = 'template_global_vars'",
                        [],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("check legacy", e))?
                    .is_some();
                Ok((serde_json::from_str(&core_raw).unwrap(), globals, has_legacy))
            })
            .unwrap()
    };

    // Seed stale `template_global_vars` on destination before remote sync arrives.
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES ('template_global_vars', '{\"stale_legacy\":99}', 500)",
                [],
            )
            .map_err(|e| {
                tt_adapter_storage_core::sqlite::map_sqlite_error("seed stale legacy", e)
            })?;
            Ok(())
        })
        .unwrap();

    // Case 1: Remote core contains non-empty `variables.global` -> decoupled & overrides stale legacy.
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/settings.json".to_string(),
                bytes: br#"{"extension_settings":{"other":"v1","variables":{"global":{"remote_key":"ok"}}}}"#.to_vec(),
                modified_ms: 4_000,
            }],
            true,
        )
        .unwrap();
    let (core1, globals1, legacy1) = read_dst_state();
    assert!(
        core1
            .pointer("/extension_settings/variables/global")
            .is_none()
    );
    assert_eq!(core1["extension_settings"]["other"], "v1");
    assert_eq!(globals1.get("remote_key"), Some(&serde_json::json!("ok")));
    assert!(globals1.get("stale_legacy").is_none());
    assert!(!legacy1);

    // Case 2: Remote core explicitly carries empty `variables.global: {}` -> clears old globals & blocks resurrection.
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES ('template_global_vars', '{\"zombie\":1}', 500)",
                [],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed zombie", e))?;
            Ok(())
        })
        .unwrap();
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/settings.json".to_string(),
                bytes: br#"{"extension_settings":{"other":"v2","variables":{"global":{}}}}"#
                    .to_vec(),
                modified_ms: 5_000,
            }],
            true,
        )
        .unwrap();
    let (core2, globals2, legacy2) = read_dst_state();
    assert!(
        core2
            .pointer("/extension_settings/variables/global")
            .is_none()
    );
    assert_eq!(core2["extension_settings"]["other"], "v2");
    assert!(
        globals2.is_empty(),
        "explicit empty global map must clear old globals"
    );
    assert!(!legacy2, "legacy template_global_vars must be retired");

    // Re-seed non-empty globals + zombie legacy row, then test Case 3.
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/settings.json".to_string(),
                bytes: br#"{"extension_settings":{"other":"v2b","variables":{"global":{"keep_until_cleared":1}}}}"#.to_vec(),
                modified_ms: 5_500,
            }],
            true,
        )
        .unwrap();
    dst_lib
        .with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO native_settings (key, raw_json, updated_at_ms)
                 VALUES ('template_global_vars', '{\"zombie2\":2}', 500)",
                [],
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed zombie2", e))?;
            Ok(())
        })
        .unwrap();

    // Case 3: Remote full `settings.json` omits `extension_settings.variables.global` ->
    // clears local `global_variables_v1` to `{}` and retires `template_global_vars` (no leftover/resurrection).
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/settings.json".to_string(),
                bytes: br#"{"extension_settings":{"other":"v3"}}"#.to_vec(),
                modified_ms: 6_000,
            }],
            true,
        )
        .unwrap();
    let (core3, globals3, legacy3) = read_dst_state();
    assert!(
        core3
            .pointer("/extension_settings/variables/global")
            .is_none()
    );
    assert_eq!(core3["extension_settings"]["other"], "v3");
    assert!(
        globals3.is_empty(),
        "omitted variables.global in full synced settings.json must clear stale local globals"
    );
    assert!(
        !legacy3,
        "omitted variables.global must retire legacy template_global_vars"
    );
}

#[tokio::test]
async fn character_sync_projection_handles_push_pull_sprite_boundary_and_delete() {
    use crate::png_card_metadata::{
        read_character_data_from_png, read_text_chunks_from_png, write_character_data_to_png,
    };
    use crate::repositories::SqliteCharacterRepository;
    use crate::repositories::character_card_codec::PLACEHOLDER_AVATAR_PNG;
    use async_trait::async_trait;
    use tt_ports::avatar_images::{AvatarImageProcessor, ImageCrop};
    use tt_ports::repositories::character_repository::CharacterRepository;

    struct NoopAvatarProcessor;

    #[async_trait]
    impl AvatarImageProcessor for NoopAvatarProcessor {
        async fn process(
            &self,
            bytes: Vec<u8>,
            _crop: Option<ImageCrop>,
        ) -> Result<Vec<u8>, DomainError> {
            Ok(bytes)
        }
    }

    let src_dir = tempfile::tempdir().expect("src tempdir");
    let src_lib = SqliteLibrary::open(src_dir.path()).expect("open src sqlite");
    let src_chars_dir = src_dir.path().join("default-user").join("characters");
    let src_default_avatar = src_dir.path().join("default-user").join("default.png");
    fs::create_dir_all(&src_chars_dir).unwrap();
    fs::write(&src_default_avatar, PLACEHOLDER_AVATAR_PNG).unwrap();

    // Without characters_dir configured, top-level character PNGs are not owned (preserves legacy tests).
    let no_chars_proj = SqliteSyncProjection::new(Arc::clone(&src_lib));
    assert!(!no_chars_proj.owns_sync_path("default-user/characters/Alice.png"));

    let src_proj =
        SqliteSyncProjection::new(Arc::clone(&src_lib)).with_characters_dir(src_chars_dir.clone());
    assert!(src_proj.owns_sync_path("default-user/characters/Alice.png"));
    assert!(
        !src_proj.owns_sync_path("default-user/characters/Alice/happy.png"),
        "sprite subpaths under characters/<name>/ MUST NOT be owned by SQLite projection"
    );
    assert!(!src_proj.owns_sync_path("default-user/characters/notes.txt"));

    let src_repo = SqliteCharacterRepository::new(
        Arc::clone(&src_lib),
        src_chars_dir.clone(),
        src_default_avatar,
        Arc::new(NoopAvatarProcessor),
    );
    let card_v1 = serde_json::json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": "Alice",
        "description": "v1 description",
        "data": { "name": "Alice", "description": "v1 description" }
    })
    .to_string();
    src_repo
        .create_with_avatar("Alice", &card_v1, None, None)
        .await
        .expect("create Alice");
    let card_v2 = serde_json::json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": "Alice",
        "description": "v2 sqlite-edited description",
        "data": { "name": "Alice", "description": "v2 sqlite-edited description" }
    })
    .to_string();
    src_repo
        .write_character_card_json("Alice", &card_v2, None, None)
        .await
        .expect("edit Alice metadata in SQLite only");

    // Disk avatar PNG on source remains pure avatar with zero chara/ccv3 chunks.
    assert!(
        read_character_data_from_png(&fs::read(src_chars_dir.join("Alice.png")).unwrap()).is_err()
    );

    // Push projection encodes authoritative SQLite card into chara + ccv3 PNG chunks.
    let projected = src_proj
        .project_selected(&|rel| rel == "default-user/characters/Alice.png", true)
        .expect("project character");
    assert_eq!(projected.len(), 1);
    assert_eq!(
        projected[0].relative_path,
        "default-user/characters/Alice.png"
    );
    let scanned = src_proj
        .scan_selected_metadata(&|rel| rel == "default-user/characters/Alice.png", true)
        .expect("scan character metadata");
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].size_bytes, projected[0].bytes.len() as u64);
    assert_eq!(scanned[0].modified_ms, projected[0].modified_ms);
    let on_demand = src_proj
        .read_projected_file("default-user/characters/Alice.png", true)
        .expect("read projected character")
        .expect("Alice projected file");
    assert_eq!(on_demand.bytes, projected[0].bytes);
    assert_eq!(on_demand.modified_ms, projected[0].modified_ms);

    let wire_chunks =
        read_text_chunks_from_png(&projected[0].bytes).expect("read projected chunks");
    assert!(wire_chunks.iter().any(|c| c.keyword == "chara"));
    assert!(wire_chunks.iter().any(|c| c.keyword == "ccv3"));
    let wire_card: serde_json::Value =
        serde_json::from_str(&read_character_data_from_png(&projected[0].bytes).unwrap()).unwrap();
    assert_eq!(
        wire_card["data"]["description"],
        "v2 sqlite-edited description"
    );

    // Pull: incoming SillyTavern PNG updates destination SQLite and writes pure avatar PNG on disk.
    let dst_dir = tempfile::tempdir().expect("dst tempdir");
    let dst_lib = SqliteLibrary::open(dst_dir.path()).expect("open dst sqlite");
    let dst_chars_dir = dst_dir.path().join("default-user").join("characters");
    let dst_proj =
        SqliteSyncProjection::new(Arc::clone(&dst_lib)).with_characters_dir(dst_chars_dir.clone());

    let incoming_png = write_character_data_to_png(PLACEHOLDER_AVATAR_PNG, &card_v2).unwrap();
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/characters/Alice.png".to_string(),
                bytes: incoming_png,
                modified_ms: 9_876,
            }],
            true,
        )
        .expect("apply character upsert");

    let dst_disk_png = fs::read(dst_chars_dir.join("Alice.png")).expect("read dst disk avatar");
    assert!(
        read_character_data_from_png(&dst_disk_png).is_err(),
        "pulled disk avatar PNG must be stripped of chara/ccv3 chunks"
    );
    let (dst_name, dst_card_json, dst_updated): (String, String, i64) = dst_lib
        .with_read(|conn| {
            conn.query_row(
                "SELECT name, full_card_json, updated_at_ms FROM characters WHERE avatar = 'Alice.png'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("read dst char", e))
        })
        .unwrap();
    assert_eq!(dst_name, "Alice");
    assert_eq!(dst_updated, 9_876);
    let dst_parsed: serde_json::Value = serde_json::from_str(&dst_card_json).unwrap();
    assert_eq!(
        dst_parsed["data"]["description"],
        "v2 sqlite-edited description"
    );

    // Delete: removes both SQLite row and disk avatar PNG cleanly.
    dst_proj
        .apply_mutations(
            &[SyncProjectedMutation::Delete {
                relative_path: "default-user/characters/Alice.png".to_string(),
            }],
            true,
        )
        .expect("apply character delete");
    assert!(!dst_chars_dir.join("Alice.png").exists());
    let remaining: i64 = dst_lib
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM characters WHERE avatar = 'Alice.png'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count dst chars", e))
        })
        .unwrap();
    assert_eq!(remaining, 0);
}

fn make_colored_avatar_png(width: u32, height: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut img = image::RgbaImage::new(width, height);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgba([
            r.wrapping_add((x % 17) as u8),
            g.wrapping_add((y % 23) as u8),
            b,
            255,
        ]);
    }
    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode colored png");
    out
}

fn make_character_card_png(avatar_png: &[u8], name: &str, desc: &str) -> Vec<u8> {
    let card_json = serde_json::json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": name,
        "data": {
            "name": name,
            "description": desc,
            "first_mes": format!("Hello from {name} ({desc})"),
        }
    })
    .to_string();
    crate::png_card_metadata::write_character_data_to_png(avatar_png, &card_json)
        .expect("embed card json in png")
}

fn seed_approved_character_script(
    lib: &SqliteLibrary,
    owner: &str,
    script_id: &str,
    content: &str,
) {
    let content_sha = tt_domain::models::script::compute_script_sha256(content);
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO scripts (
                scope_kind, owner_id, id, name, enabled, content, content_sha256,
                approved_sha256, updated_at_ms
             ) VALUES ('character', ?1, ?2, 'Local Approved', 1, ?3, ?4, ?4, 1000)",
            params![owner, script_id, content, &content_sha],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed script", e))?;
        tx.execute(
            "INSERT OR REPLACE INTO script_scope_seed_state (scope_kind, owner_id, seeded_at_ms)
             VALUES ('character', ?1, 1000)",
            [owner],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed script state", e))?;
        Ok(())
    })
    .expect("seed approved character script");
}

#[test]
fn character_sync_replace_wipes_old_scripts_approvals_and_seed_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let chars_dir = temp.path().join("default-user").join("characters");
    let proj = SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir);

    let card_a = make_character_card_png(&make_colored_avatar_png(2, 2, 10, 20, 30), "Alice", "v1");
    proj.apply_mutations(
        &[SyncProjectedMutation::Upsert {
            relative_path: "default-user/characters/Alice.png".to_string(),
            bytes: card_a,
            modified_ms: 1_000,
        }],
        true,
    )
    .expect("initial upsert");
    seed_approved_character_script(&lib, "Alice", "s1", "console.log('trusted-v1');");

    // Remote overwrites `Alice.png` with another character card without syncing scripts.
    let card_b = make_character_card_png(
        &make_colored_avatar_png(2, 2, 200, 10, 10),
        "Alice",
        "impostor-v2",
    );
    proj.apply_mutations(
        &[SyncProjectedMutation::Upsert {
            relative_path: "default-user/characters/Alice.png".to_string(),
            bytes: card_b,
            modified_ms: 2_000,
        }],
        true,
    )
    .expect("overwrite upsert");

    let (scripts_count, seed_count): (i64, i64) = lib
        .with_read(|conn| {
            let s = conn
                .query_row(
                    "SELECT COUNT(*) FROM scripts WHERE scope_kind = 'character' AND owner_id = 'Alice'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count scripts", e))?;
            let st = conn
                .query_row(
                    "SELECT COUNT(*) FROM script_scope_seed_state WHERE scope_kind = 'character' AND owner_id = 'Alice'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count seed", e))?;
            Ok((s, st))
        })
        .unwrap();
    assert_eq!(
        scripts_count, 0,
        "Sync overwrite MUST wipe prior character scripts & approvals"
    );
    assert_eq!(
        seed_count, 0,
        "Sync overwrite MUST wipe prior character seed state"
    );
}

#[test]
fn character_sync_delete_and_recreate_wipes_orphan_scripts_and_seed_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let chars_dir = temp.path().join("default-user").join("characters");
    let proj = SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir);

    let card_v1 =
        make_character_card_png(&make_colored_avatar_png(2, 2, 10, 20, 30), "Alice", "v1");
    proj.apply_mutations(
        &[SyncProjectedMutation::Upsert {
            relative_path: "default-user/characters/Alice.png".to_string(),
            bytes: card_v1,
            modified_ms: 1_000,
        }],
        true,
    )
    .unwrap();
    seed_approved_character_script(&lib, "Alice", "s1", "console.log('old');");

    // Delete via Sync: must immediately clear scripts and seed state too.
    proj.apply_mutations(
        &[SyncProjectedMutation::Delete {
            relative_path: "default-user/characters/Alice.png".to_string(),
        }],
        true,
    )
    .unwrap();

    let (after_del_scripts, after_del_seed): (i64, i64) = lib
        .with_read(|conn| {
            let s = conn
                .query_row(
                    "SELECT COUNT(*) FROM scripts WHERE scope_kind = 'character' AND owner_id = 'Alice'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count scripts", e))?;
            let st = conn
                .query_row(
                    "SELECT COUNT(*) FROM script_scope_seed_state WHERE scope_kind = 'character' AND owner_id = 'Alice'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count seed", e))?;
            Ok((s, st))
        })
        .unwrap();
    assert_eq!(
        after_del_scripts, 0,
        "Sync delete must not leave orphan scripts"
    );
    assert_eq!(
        after_del_seed, 0,
        "Sync delete must not leave orphan seed state"
    );

    // Recreate same-name character via Sync: stays completely clean with zero inherited scripts/seed state.
    let card_v2 = make_character_card_png(
        &make_colored_avatar_png(2, 2, 50, 200, 50),
        "Alice",
        "v2-fresh",
    );
    proj.apply_mutations(
        &[SyncProjectedMutation::Upsert {
            relative_path: "default-user/characters/Alice.png".to_string(),
            bytes: card_v2,
            modified_ms: 2_000,
        }],
        true,
    )
    .unwrap();
    let count: i64 = lib
        .with_read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM scripts WHERE scope_kind = 'character' AND owner_id = 'Alice'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count scripts", e))
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn character_and_script_same_batch_preserves_remote_scripts_without_inheriting_approval_in_either_order()
 {
    use tt_adapter_storage_core::sqlite::migration::sha256_hex;

    let script_owner_hash = sha256_hex(b"Alice");
    let script_rel_path = format!(
        "_tauritavern/extension-store/.tauritavern/scripts/character/{script_owner_hash}.json"
    );
    let script_content = "console.log('same-content-as-old-approved');";
    let script_doc = serde_json::json!({
        "version": 1,
        "scopeKind": "character",
        "ownerId": "Alice",
        "seededAtMs": 5555,
        "scripts": [
            {
                "id": "s1",
                "isFolder": false,
                "name": "Synced Script",
                "enabled": true,
                "content": script_content,
                "updatedAtMs": 5555
            }
        ]
    });
    let script_bytes = serde_json::to_vec(&script_doc).unwrap();
    let new_card = make_character_card_png(
        &make_colored_avatar_png(2, 2, 10, 150, 240),
        "Alice",
        "replacement-card",
    );

    // Run both input mutation orders: [Script, Character] AND [Character, Script].
    for script_first in [true, false] {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user").join("characters");
        let proj = SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir);

        let old_card = make_character_card_png(
            &make_colored_avatar_png(2, 2, 200, 20, 20),
            "Alice",
            "old-card",
        );
        proj.apply_mutations(
            &[SyncProjectedMutation::Upsert {
                relative_path: "default-user/characters/Alice.png".to_string(),
                bytes: old_card,
                modified_ms: 1_000,
            }],
            true,
        )
        .unwrap();
        // Locally approve exact same `(id="s1", content)` under the OLD character.
        seed_approved_character_script(&lib, "Alice", "s1", script_content);

        let char_mut = SyncProjectedMutation::Upsert {
            relative_path: "default-user/characters/Alice.png".to_string(),
            bytes: new_card.clone(),
            modified_ms: 5_555,
        };
        let script_mut = SyncProjectedMutation::Upsert {
            relative_path: script_rel_path.clone(),
            bytes: script_bytes.clone(),
            modified_ms: 5_555,
        };
        let batch = if script_first {
            vec![script_mut, char_mut]
        } else {
            vec![char_mut, script_mut]
        };

        proj.apply_mutations(&batch, true)
            .expect("same-batch character + script sync succeeds");

        let row: (String, Option<String>) = lib
            .with_read(|conn| {
                conn.query_row(
                    "SELECT content, approved_sha256
                     FROM scripts
                     WHERE scope_kind = 'character' AND owner_id = 'Alice' AND id = 's1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| {
                    tt_adapter_storage_core::sqlite::map_sqlite_error("read synced script", e)
                })
            })
            .expect("remote script from the same batch MUST be preserved");
        assert_eq!(row.0, script_content);
        assert_eq!(
            row.1, None,
            "same-batch character overwrite MUST NOT let new character inherit old approved_sha256 (script_first={script_first})"
        );
    }
}

#[test]
fn character_sync_mid_batch_avatar_failure_blocks_projection_and_recovers_full_batch() {
    use crate::png_card_metadata::strip_character_data_from_png;
    use crate::repositories::character_avatar_outbox::test_hooks::ScopedAvatarPublishFailure;
    use crate::repositories::export_character_structured_files;

    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let chars_dir = temp.path().join("default-user").join("characters");
    let proj = SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());

    let avatar_alice = make_colored_avatar_png(2, 2, 240, 20, 20);
    let avatar_bob = make_colored_avatar_png(2, 2, 20, 240, 20);
    let avatar_carol = make_colored_avatar_png(2, 2, 20, 20, 240);

    let batch = vec![
        SyncProjectedMutation::Upsert {
            relative_path: "default-user/characters/Alice.png".to_string(),
            bytes: make_character_card_png(&avatar_alice, "Alice", "desc-a"),
            modified_ms: 1_000,
        },
        SyncProjectedMutation::Upsert {
            relative_path: "default-user/characters/Bob.png".to_string(),
            bytes: make_character_card_png(&avatar_bob, "Bob", "desc-b"),
            modified_ms: 1_000,
        },
        SyncProjectedMutation::Upsert {
            relative_path: "default-user/characters/Carol.png".to_string(),
            bytes: make_character_card_png(&avatar_carol, "Carol", "desc-c"),
            modified_ms: 1_000,
        },
    ];

    // Fail the 2nd avatar (`Bob.png`) persistently!
    let _fail_bob = ScopedAvatarPublishFailure::persistent(
        chars_dir.join("Bob.png"),
        "simulated mid-batch disk error",
    );

    let err = proj
        .apply_mutations(&batch, true)
        .expect_err("mid-batch avatar failure must return error");
    assert!(err.to_string().contains("Bob.png"), "{err}");

    // `Alice.png` was published & cleared; `Bob.png` and `Carol.png` remain durably pending.
    assert!(chars_dir.join("Alice.png").is_file());
    assert!(!chars_dir.join("Bob.png").exists());
    assert!(!chars_dir.join("Carol.png").exists());

    // While `Bob`/`Carol` remain unpublished, ALL projection/scan/read/backup paths MUST fail
    // closed instead of emitting PLACEHOLDER_AVATAR_PNG or pushing corrupted combos to peers!
    assert!(
        proj.scan_selected_metadata(&|p| p.starts_with("default-user/characters/"), true)
            .is_err(),
        "scan_selected_metadata MUST block projection while avatars are pending"
    );
    assert!(
        proj.project_selected(&|p| p.starts_with("default-user/characters/"), true)
            .is_err(),
        "project_selected MUST block projection while avatars are pending"
    );
    assert!(
        proj.read_projected_file("default-user/characters/Bob.png", true)
            .is_err(),
        "read_projected_file MUST block projection while Bob.png is pending"
    );
    assert!(
        export_character_structured_files(&lib, &chars_dir).is_err(),
        "user backup export MUST block while avatars are pending"
    );

    // Lift failure and simulate restart with a fresh `SqliteSyncProjection`.
    drop(_fail_bob);
    let restarted_proj =
        SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());
    let scanned = restarted_proj
        .scan_selected_metadata(&|p| p.starts_with("default-user/characters/"), true)
        .expect("restarted projection automatically recovers all remaining avatars");
    assert_eq!(scanned.len(), 3);

    // All three avatars on disk now match their exact pure avatar bytes (never placeholder!).
    assert_eq!(
        fs::read(chars_dir.join("Alice.png")).unwrap(),
        strip_character_data_from_png(&avatar_alice).unwrap()
    );
    assert_eq!(
        fs::read(chars_dir.join("Bob.png")).unwrap(),
        strip_character_data_from_png(&avatar_bob).unwrap()
    );
    assert_eq!(
        fs::read(chars_dir.join("Carol.png")).unwrap(),
        strip_character_data_from_png(&avatar_carol).unwrap()
    );
}

#[test]
fn character_sync_scan_metadata_streams_without_retaining_all_png_bytes_and_matches_read() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let chars_dir = temp.path().join("default-user").join("characters");
    let proj = SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir);

    // Create 12 distinct high-entropy character PNGs to verify streaming scan matches on-demand read
    // byte-for-byte in size and modified_ms without retaining Vec<SyncProjectedFile>.
    let mut mutations = Vec::new();
    for i in 0..12u8 {
        let avatar = make_colored_avatar_png(64, 64, i * 19, i * 11, i * 7);
        let name = format!("StreamHero_{i:02}");
        let card = make_character_card_png(&avatar, &name, &"lore ".repeat(200));
        mutations.push(SyncProjectedMutation::Upsert {
            relative_path: format!("default-user/characters/{name}.png"),
            bytes: card,
            modified_ms: 10_000 + u64::from(i),
        });
    }
    proj.apply_mutations(&mutations, true)
        .expect("apply 12 characters");

    let scanned = proj
        .scan_selected_metadata(&|p| p.starts_with("default-user/characters/"), true)
        .expect("stream scan metadata");
    assert_eq!(scanned.len(), 12);

    for entry in &scanned {
        let on_demand = proj
            .read_projected_file(&entry.relative_path, true)
            .expect("read projected file")
            .expect("entry exists");
        assert_eq!(
            entry.size_bytes,
            on_demand.bytes.len() as u64,
            "streamed scan size must match on-demand read byte-for-byte for {}",
            entry.relative_path
        );
        assert_eq!(entry.modified_ms, on_demand.modified_ms);
    }
}

#[test]
fn e1_projection_meta_cache_hits_across_reopen_and_invalidates_on_any_domain_or_disk_mutation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let chars_dir = temp.path().join("default-user").join("characters");

    let avatar_v1 = make_colored_avatar_png(32, 32, 200, 30, 30);
    let avatar_v2 = make_colored_avatar_png(48, 48, 20, 210, 80);
    let char_png_v1 = make_character_card_png(&avatar_v1, "CacheHero", "Initial lore");

    let world_entry_content = "Ancient stone castle on the cliff.";
    let world_entry_sha =
        tt_adapter_storage_core::sqlite::migration::sha256_hex(world_entry_content.as_bytes());
    let world_json_v1 = serde_json::to_vec(&serde_json::json!({
        "entries": {
            "0": {
                "uid": 0,
                "key": ["castle"],
                "content": world_entry_content,
                "comment": "Castle",
                "disable": false
            }
        }
    }))
    .unwrap();
    let world_l1_v1 = serde_json::to_vec(&serde_json::json!({
        "entries": {
            "0": {
                "l1Card": "Ancient cliffside castle summary",
                "l1Source": "manual",
                "l1ContentSha256": world_entry_sha
            }
        }
    }))
    .unwrap();
    let preset_json_v1 = serde_json::to_vec(&serde_json::json!({
        "name": "MyPreset",
        "temperature": 0.8
    }))
    .unwrap();
    let scripts_json_v1 = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "scopeKind": "global",
        "ownerId": "",
        "scripts": [{
            "id": "sc-1",
            "name": "Helper",
            "enabled": true,
            "content": "console.log('v1');",
            "displayOrder": 0,
            "updatedAtMs": 5000
        }]
    }))
    .unwrap();
    let chat_state_v1 = serde_json::to_vec(&serde_json::json!({
        "variables": { "hp": 100 },
        "sceneWorkingSet": {},
        "createdAtMs": 6000
    }))
    .unwrap();
    let empty_manifest_only = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "stateId": "state-empty"
    }))
    .unwrap();

    {
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let proj =
            SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());
        proj.apply_mutations(
            &[
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/characters/CacheHero.png".to_string(),
                    bytes: char_png_v1,
                    modified_ms: 4_000,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/worlds/LoreBook.json".to_string(),
                    bytes: world_json_v1,
                    modified_ms: 4_100,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/worlds/.tauritavern/LoreBook.l1.json".to_string(),
                    bytes: world_l1_v1,
                    modified_ms: 4_200,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "default-user/OpenAI Settings/MyPreset.json".to_string(),
                    bytes: preset_json_v1,
                    modified_ms: 4_300,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "_tauritavern/extension-store/.tauritavern/scripts/global.json"
                        .to_string(),
                    bytes: scripts_json_v1,
                    modified_ms: 4_400,
                },
                SyncProjectedMutation::Upsert {
                    relative_path:
                        "_tauritavern/agent-workspaces/chats/ws1/persistent-states/st1/state.json"
                            .to_string(),
                    bytes: chat_state_v1,
                    modified_ms: 4_500,
                },
                SyncProjectedMutation::Upsert {
                    relative_path: "_tauritavern/agent-workspaces/chats/ws1/persistent-states/state-empty/manifest.json".to_string(),
                    bytes: empty_manifest_only,
                    modified_ms: 4_600,
                },
            ],
            true,
        )
        .expect("seed all 6 cached domains");

        // Scan #1: Cold cache — computes all 6 domains (+ omitted manifest-only chat state) and
        // persists `projected_size` + `projected_sha256` to `sync_projection_meta_cache`.
        let scan1 = proj
            .scan_selected_metadata(&|_| true, true)
            .expect("scan 1");
        let (hits1, misses1) = proj.last_scan_cache_stats();
        assert_eq!(hits1, 0, "cold scan should have 0 cache hits");
        assert!(
            misses1 >= 7,
            "cold scan must miss all 6 domains + omitted row, got {misses1}"
        );

        for entry in &scan1 {
            let file = proj
                .read_projected_file(&entry.relative_path, true)
                .unwrap()
                .expect("projected file exists");
            assert_eq!(
                entry.size_bytes,
                file.bytes.len() as u64,
                "cold scan size mismatch for {}",
                entry.relative_path
            );
        }

        let cached_sha_count: i64 = lib
            .with_read(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sync_projection_meta_cache WHERE is_omitted = 0 AND LENGTH(projected_sha256) = 64",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count cached sha256 rows", e))
            })
            .unwrap();
        assert_eq!(cached_sha_count, 6);
    }

    // Reopen SQLite from scratch (simulating app restart): Scan #2 MUST hit 100% cache!
    let lib = SqliteLibrary::open(temp.path()).expect("reopen sqlite");
    let proj = SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir.clone());
    let scan2 = proj
        .scan_selected_metadata(&|_| true, true)
        .expect("scan 2");
    let (hits2, misses2) = proj.last_scan_cache_stats();
    assert_eq!(
        misses2, 0,
        "warm scan after reopen MUST achieve 0 cache misses (zero double serialization)"
    );
    assert!(hits2 >= 7, "expected >= 7 cache hits, got {hits2}");
    for entry in &scan2 {
        let file = proj
            .read_projected_file(&entry.relative_path, true)
            .unwrap()
            .expect("projected file exists");
        assert_eq!(
            entry.size_bytes,
            file.bytes.len() as u64,
            "warm scan size mismatch for {}",
            entry.relative_path
        );
    }

    // Mutate preset via raw SQL (trigger must auto-purge ONLY the preset cache row!) AND replace
    // the character's physical avatar PNG on disk (disk stat fingerprint must invalidate ONLY the
    // character cache entry!).
    lib.with_tx(|tx| {
        tx.execute(
            "UPDATE presets SET raw_json = '{\"name\":\"MyPreset\",\"temperature\":0.99,\"extra\":\"longer\"}', revision = 2 WHERE name = 'MyPreset'",
            [],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("update preset raw", e))?;
        Ok(())
    })
    .unwrap();
    let stripped_v2 = crate::png_card_metadata::strip_character_data_from_png(&avatar_v2).unwrap();
    std::fs::write(chars_dir.join("CacheHero.png"), &stripped_v2).unwrap();

    let scan3 = proj
        .scan_selected_metadata(&|_| true, true)
        .expect("scan 3");
    let (hits3, misses3) = proj.last_scan_cache_stats();
    assert_eq!(
        misses3, 2,
        "ONLY the mutated preset + disk-updated character should miss cache, got hits={hits3} misses={misses3}"
    );
    assert!(hits3 >= 5, "untouched domains must remain cache hits");
    for entry in &scan3 {
        let file = proj
            .read_projected_file(&entry.relative_path, true)
            .unwrap()
            .expect("projected file exists");
        assert_eq!(
            entry.size_bytes,
            file.bytes.len() as u64,
            "post-mutation scan size mismatch for {}",
            entry.relative_path
        );
    }
}

#[test]
fn e1_apply_mutations_streams_staged_files_coalesces_and_rejects_symlink_staged_paths() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
    let chars_dir = temp.path().join("default-user").join("characters");
    let proj = SqliteSyncProjection::new(Arc::clone(&lib)).with_characters_dir(chars_dir);

    let staging_dir = temp.path().join("staged");
    std::fs::create_dir_all(&staging_dir).unwrap();

    let avatar = make_colored_avatar_png(16, 16, 10, 90, 200);
    let char_png = make_character_card_png(&avatar, "StagedHero", "Staged card description");
    let staged_char = staging_dir.join("0001.bin");
    let staged_preset_old = staging_dir.join("0002.bin");
    let staged_preset_new = staging_dir.join("0003.bin");
    let staged_deleted = staging_dir.join("0004.bin");

    std::fs::write(&staged_char, &char_png).unwrap();
    std::fs::write(
        &staged_preset_old,
        b"not valid json (must be skipped by coalescing)",
    )
    .unwrap();
    std::fs::write(&staged_preset_new, br#"{"name":"CleanPreset","temp":0.5}"#).unwrap();
    std::fs::write(&staged_deleted, b"deleted before apply (must be skipped)").unwrap();

    proj.apply_mutations(
        &[
            SyncProjectedMutation::UpsertStaged {
                relative_path: "default-user/characters/StagedHero.png".to_string(),
                staged_path: staged_char,
                staged_reader: None,
                modified_ms: 1_000,
            },
            SyncProjectedMutation::UpsertStaged {
                relative_path: "default-user/OpenAI Settings/CleanPreset.json".to_string(),
                staged_path: staged_preset_old,
                staged_reader: None,
                modified_ms: 1_000,
            },
            SyncProjectedMutation::UpsertStaged {
                relative_path: "default-user/OpenAI Settings/CleanPreset.json".to_string(),
                staged_path: staged_preset_new,
                staged_reader: None,
                modified_ms: 2_000,
            },
            SyncProjectedMutation::UpsertStaged {
                relative_path: "default-user/OpenAI Settings/DropMe.json".to_string(),
                staged_path: staged_deleted,
                staged_reader: None,
                modified_ms: 1_000,
            },
            SyncProjectedMutation::Delete {
                relative_path: "default-user/OpenAI Settings/DropMe.json".to_string(),
            },
        ],
        true,
    )
    .expect("apply staged mutations with coalescing");

    let hero = proj
        .read_projected_file("default-user/characters/StagedHero.png", true)
        .unwrap()
        .expect("staged character applied");
    assert!(
        crate::png_card_metadata::read_character_data_from_png(&hero.bytes)
            .unwrap()
            .contains("Staged card description")
    );
    let preset = proj
        .read_projected_file("default-user/OpenAI Settings/CleanPreset.json", true)
        .unwrap()
        .expect("coalesced staged preset applied");
    assert!(String::from_utf8_lossy(&preset.bytes).contains("0.5"));
    assert!(
        proj.read_projected_file("default-user/OpenAI Settings/DropMe.json", true)
            .unwrap()
            .is_none()
    );

    #[cfg(unix)]
    {
        let outside = temp.path().join("outside.json");
        std::fs::write(&outside, br#"{"name":"SymlinkTrap"}"#).unwrap();
        let link = staging_dir.join("evil-link.bin");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let err = proj
            .apply_mutations(
                &[SyncProjectedMutation::UpsertStaged {
                    relative_path: "default-user/OpenAI Settings/SymlinkTrap.json".to_string(),
                    staged_path: link,
                    staged_reader: None,
                    modified_ms: 3_000,
                }],
                true,
            )
            .expect_err("symlink staged_path MUST be refused");
        assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

        // P1-04: FIFO staged_path MUST be refused non-blockingly without hanging SQLite tx.
        let fifo_path = staging_dir.join("evil-fifo.bin");
        let c_fifo = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
        // SAFETY: `c_fifo` is NUL-terminated and points to a fresh path inside tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let fifo_err = proj
            .apply_mutations(
                &[SyncProjectedMutation::UpsertStaged {
                    relative_path: "default-user/OpenAI Settings/FifoTrap.json".to_string(),
                    staged_path: fifo_path,
                    staged_reader: None,
                    modified_ms: 3_001,
                }],
                true,
            )
            .expect_err("FIFO staged_path MUST be refused immediately");
        assert!(
            matches!(fifo_err, DomainError::InvalidData(_)),
            "{fifo_err:?}"
        );
    }
}

#[test]
fn e1_projection_meta_cache_skips_stale_backfill_when_mutation_epoch_advances() {
    let temp = tempfile::tempdir().expect("tempdir");
    let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");

    // Capture epoch before a concurrent write mutates the database.
    let stale_epoch = lib.mutation_epoch();
    lib.with_tx(|tx| {
        tx.execute(
            "INSERT INTO presets (preset_type, name, raw_json, sha256, revision, updated_at_ms)
             VALUES ('openai', 'EpochPreset', '{\"name\":\"EpochPreset\",\"temp\":0.8}', 'sha-v2', 2, 2000)",
            [],
        )
        .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("seed epoch preset", e))?;
        Ok(())
    })
    .expect("concurrent write advances mutation_epoch");
    assert!(lib.mutation_epoch() > stale_epoch);

    // Attempt to backfill a stale cache entry computed at `stale_epoch` -> MUST be silently skipped.
    super::meta_cache::persist_projection_cache_updates(
        &lib,
        stale_epoch,
        &[super::meta_cache::ProjectionCacheUpdate {
            relative_path: "default-user/OpenAI Settings/EpochPreset.json".to_string(),
            domain: super::meta_cache::DOMAIN_PRESET,
            scope_key: "EpochPreset".to_string(),
            source_fingerprint: "stale-fp".to_string(),
            projected_size: 999_999,
            projected_sha256: "0".repeat(64),
            is_omitted: false,
        }],
    );

    let cached_rows: i64 = lib
        .with_read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM sync_projection_meta_cache", [], |r| {
                r.get(0)
            })
            .map_err(|e| tt_adapter_storage_core::sqlite::map_sqlite_error("count cache", e))
        })
        .unwrap();
    assert_eq!(
        cached_rows, 0,
        "stale cache backfill after mutation_epoch advance MUST NOT write rows"
    );
}
