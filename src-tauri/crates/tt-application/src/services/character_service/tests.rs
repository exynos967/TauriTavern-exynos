use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use tt_domain::errors::DomainError;
use tt_domain::models::character::Character;
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_ports::avatar_images::ImageCrop;
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::agent_workspace_lifecycle_repository::{
    AgentChatWorkspaceDeletion, AgentPersistentStatePrune, AgentPersistentStatePruneRequest,
    AgentWorkspaceLifecycleRepository,
};
use tt_ports::repositories::character_repository::{
    CharacterChat, CharacterCreateResult, CharacterExportSnapshot, CharacterRepository,
    StoredCharacter,
};
use tt_ports::repositories::chat_repository::{
    CharacterChatIdentity, ChatBackupCatalogEntry, ChatRepository, ChatSearchResult,
};
use tt_ports::repositories::chat_types::{
    ChatMessageSearchHit, ChatMessageSearchQuery, ChatMessagesReadResult, ChatPayloadChunk,
    ChatPayloadCursor, ChatPayloadTail, FindLastMessageQuery, LocatedChatMessage,
    PinnedCharacterChat,
};

use super::CharacterService;
use crate::dto::character_dto::{
    BulkMergeCharacterCardDataDto, BulkMergeCharacterCardDataFilterDto, DeleteCharacterDto,
    ExportCharacterContentDto,
};
use crate::dto::chat_history_dto::{ChatHistoryLocator, CurrentCommitReason};
use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
use crate::services::chat_history_coordinator::ChatHistoryCoordinator;
use crate::services::noop_deps_test_support::NoopDeps;
use crate::services::prompt_template_service::HostVariableScopeCoordinator;
use crate::test_support::StaticRunActivity;

#[test]
fn indexed_world_name_reserves_suffix_bytes() {
    let ascii = CharacterService::indexed_world_name(&"a".repeat(250), 2)
        .expect("allocate maximum-length ASCII name");
    assert!(ascii.ends_with(" (2)"));
    assert!(format!("{ascii}.json").len() <= 255);

    let unicode = CharacterService::indexed_world_name(&"中".repeat(83), 2)
        .expect("allocate maximum-length Unicode name");
    assert!(unicode.ends_with(" (2)"));
    assert!(format!("{unicode}.json").len() <= 255);
}

#[test]
fn invalid_bulk_merge_avatar_filename_fails_fast() {
    let error = CharacterService::normalize_merge_avatar_filename("../Alice.png").unwrap_err();

    assert!(error.to_string().contains("Invalid avatar filename"));
}

#[derive(Default)]
struct InMemoryCharacterRepo {
    avatars: StdMutex<Vec<String>>,
    cards: StdMutex<HashMap<String, String>>,
    deleted: StdMutex<Vec<(String, bool)>>,
    export_conflicts_remaining: AtomicUsize,
    export_snapshot_reads: AtomicUsize,
    export_verify_calls: AtomicUsize,
}

impl InMemoryCharacterRepo {
    fn insert_card(&self, stem: &str, card_json: &str) {
        let avatar = format!("{stem}.png");
        let mut avatars = self.avatars.lock().unwrap();
        if !avatars.contains(&avatar) {
            avatars.push(avatar);
        }
        self.cards
            .lock()
            .unwrap()
            .insert(stem.to_string(), card_json.to_string());
    }
}

#[async_trait]
impl CharacterRepository for InMemoryCharacterRepo {
    async fn find_by_name(&self, name: &str) -> Result<StoredCharacter, DomainError> {
        if let Some(card_json) = self.cards.lock().unwrap().get(name).cloned() {
            Ok(StoredCharacter {
                character: Character {
                    name: name.to_string(),
                    avatar: format!("{name}.png"),
                    ..Default::default()
                },
                card_json,
            })
        } else {
            Err(DomainError::NotFound(format!(
                "Character not found: {name}"
            )))
        }
    }

    async fn find_all(&self) -> Result<Vec<Character>, DomainError> {
        Ok(self
            .avatars
            .lock()
            .unwrap()
            .iter()
            .map(|avatar| Character {
                name: avatar.strip_suffix(".png").unwrap_or(avatar).to_string(),
                avatar: avatar.clone(),
                ..Default::default()
            })
            .collect())
    }

    async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
        Ok(self.avatars.lock().unwrap().clone())
    }

    async fn delete(&self, name: &str, delete_chats: bool) -> Result<(), DomainError> {
        self.deleted
            .lock()
            .unwrap()
            .push((name.to_string(), delete_chats));
        self.cards.lock().unwrap().remove(name);
        self.avatars
            .lock()
            .unwrap()
            .retain(|avatar| avatar != &format!("{name}.png"));
        Ok(())
    }

    async fn write_character_card_json(
        &self,
        name: &str,
        character_card_json: &str,
        _: Option<&Path>,
        _: Option<ImageCrop>,
    ) -> Result<(), DomainError> {
        self.cards
            .lock()
            .unwrap()
            .insert(name.to_string(), character_card_json.to_string());
        Ok(())
    }

    async fn rename(&self, _: &str, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn duplicate(&self, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn import_character(
        &self,
        _: &Path,
        _: Option<String>,
    ) -> Result<StoredCharacter, DomainError> {
        unimplemented!()
    }
    async fn replace_character(
        &self,
        _: &Path,
        _: &str,
        _: &str,
    ) -> Result<StoredCharacter, DomainError> {
        unimplemented!()
    }

    async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError> {
        self.cards
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| DomainError::NotFound(format!("Card not found: {name}")))
    }

    async fn read_character_export_snapshot(
        &self,
        name: &str,
    ) -> Result<CharacterExportSnapshot, DomainError> {
        let rev = self.export_snapshot_reads.fetch_add(1, Ordering::AcqRel) as i64 + 1;
        let card_json = self.read_character_card_json(name).await?;
        Ok(CharacterExportSnapshot {
            card_json,
            avatar_bytes: Vec::new(),
            revision: Some(rev),
        })
    }

    async fn verify_character_export_snapshot_revision(
        &self,
        _name: &str,
        _snapshot: &CharacterExportSnapshot,
    ) -> Result<(), DomainError> {
        self.export_verify_calls.fetch_add(1, Ordering::AcqRel);
        let remaining = self.export_conflicts_remaining.load(Ordering::Acquire);
        if remaining > 0 {
            self.export_conflicts_remaining
                .fetch_sub(1, Ordering::AcqRel);
            return Err(DomainError::Conflict("concurrent modification".to_string()));
        }
        Ok(())
    }

    async fn export_character_png_bytes(&self, _: &str, _: &str) -> Result<Vec<u8>, DomainError> {
        unimplemented!()
    }
    async fn create_with_avatar(
        &self,
        _: &str,
        _: &str,
        _: Option<&Path>,
        _: Option<ImageCrop>,
    ) -> Result<CharacterCreateResult, DomainError> {
        unimplemented!()
    }
    async fn get_character_chats(
        &self,
        _: &str,
        _: bool,
    ) -> Result<Vec<CharacterChat>, DomainError> {
        unimplemented!()
    }
    async fn clear_cache(&self) -> Result<(), DomainError> {
        Ok(())
    }
}

#[derive(Default)]
struct StubChatRepo {
    identities: StdMutex<HashMap<String, Vec<CharacterChatIdentity>>>,
    auto_backups: StdMutex<Vec<(String, String)>>,
    backup_notified: Notify,
}

#[async_trait]
impl ChatRepository for StubChatRepo {
    async fn save(&self, _: &Chat) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn get_chat(&self, _: &str, _: &str) -> Result<Chat, DomainError> {
        unimplemented!()
    }
    async fn delete_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn rename_chat(&self, _: &str, _: &str, _: &str) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn add_message(&self, _: &str, _: &str, _: ChatMessage) -> Result<Chat, DomainError> {
        unimplemented!()
    }
    async fn search_chats(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn list_chat_summaries(
        &self,
        _: Option<&str>,
        _: bool,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn list_recent_chat_summaries(
        &self,
        _: Option<&str>,
        _: bool,
        _: usize,
        _: &[PinnedCharacterChat],
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn backup_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
        Ok(())
    }
    async fn backup_chat_automatic(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<(), DomainError> {
        self.auto_backups
            .lock()
            .unwrap()
            .push((character_name.to_string(), file_name.to_string()));
        self.backup_notified.notify_waiters();
        Ok(())
    }
    async fn list_chat_backups(&self) -> Result<Vec<ChatSearchResult>, DomainError> {
        unimplemented!()
    }
    async fn list_chat_backup_catalog(&self) -> Result<Vec<ChatBackupCatalogEntry>, DomainError> {
        unimplemented!()
    }
    async fn open_chat_backup_download(&self, _: &str) -> Result<Box<dyn ByteReader>, DomainError> {
        unimplemented!()
    }
    async fn restore_character_chat_backup(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn delete_chat_backup(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn get_chat_payload(&self, _: &str, _: &str) -> Result<Vec<Value>, DomainError> {
        unimplemented!()
    }
    async fn get_chat_payload_bytes(&self, _: &str, _: &str) -> Result<Vec<u8>, DomainError> {
        unimplemented!()
    }
    async fn get_chat_payload_tail_lines(
        &self,
        _: &str,
        _: &str,
        _: usize,
    ) -> Result<ChatPayloadTail, DomainError> {
        unimplemented!()
    }
    async fn get_chat_payload_before_lines(
        &self,
        _: &str,
        _: &str,
        _: ChatPayloadCursor,
        _: usize,
    ) -> Result<ChatPayloadChunk, DomainError> {
        unimplemented!()
    }
    async fn import_chat_payload(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &Path,
        _: &str,
    ) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_summary(
        &self,
        _: &str,
        _: &str,
        _: bool,
    ) -> Result<ChatSearchResult, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_metadata(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_integrity(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<String>, DomainError> {
        unimplemented!()
    }
    async fn list_character_chat_identities(
        &self,
        character_name: &str,
    ) -> Result<Vec<CharacterChatIdentity>, DomainError> {
        Ok(self
            .identities
            .lock()
            .unwrap()
            .get(character_name)
            .cloned()
            .unwrap_or_default())
    }
    async fn has_character_chat_with_integrity(
        &self,
        _: &str,
        _: &str,
    ) -> Result<bool, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
        unimplemented!()
    }
    async fn set_character_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn update_character_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn rename_character_chat_store_key(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn delete_character_chat_store_json(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn list_character_chat_store_keys(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Vec<String>, DomainError> {
        unimplemented!()
    }
    async fn find_last_character_chat_message(
        &self,
        _: &str,
        _: &str,
        _: FindLastMessageQuery,
    ) -> Result<Option<LocatedChatMessage>, DomainError> {
        unimplemented!()
    }
    async fn read_character_chat_messages(
        &self,
        _: &str,
        _: &str,
        _: &[usize],
    ) -> Result<ChatMessagesReadResult, DomainError> {
        unimplemented!()
    }
    async fn get_character_chat_raw_message(
        &self,
        _: &str,
        _: &str,
        _: usize,
    ) -> Result<Option<Value>, DomainError> {
        unimplemented!()
    }
    async fn search_character_chat_messages(
        &self,
        _: &str,
        _: &str,
        _: ChatMessageSearchQuery,
    ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
        unimplemented!()
    }
}

#[derive(Default)]
struct RecordingLifecycleRepo {
    deleted_workspaces: Mutex<Vec<String>>,
}

#[async_trait]
impl AgentWorkspaceLifecycleRepository for RecordingLifecycleRepo {
    async fn copy_persistent_states(&self, _: &str, _: &str) -> Result<(), DomainError> {
        Ok(())
    }
    async fn delete_chat_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<AgentChatWorkspaceDeletion, DomainError> {
        self.deleted_workspaces
            .lock()
            .await
            .push(workspace_id.to_string());
        Ok(AgentChatWorkspaceDeletion {
            workspace_id: workspace_id.to_string(),
            removed: true,
            run_ids: Vec::new(),
        })
    }
    async fn prune_persistent_states(
        &self,
        workspace_id: &str,
        _: AgentPersistentStatePruneRequest,
    ) -> Result<AgentPersistentStatePrune, DomainError> {
        Ok(AgentPersistentStatePrune {
            workspace_id: workspace_id.to_string(),
            removed_state_ids: Vec::new(),
        })
    }
}

fn make_character_service(
    char_repo: Arc<InMemoryCharacterRepo>,
    chat_repo: Arc<StubChatRepo>,
    lifecycle_repo: Arc<RecordingLifecycleRepo>,
    active_runs: Vec<String>,
) -> (
    CharacterService,
    Arc<HostVariableScopeCoordinator>,
    Arc<ChatHistoryCoordinator>,
) {
    let lifecycle = Arc::new(AgentWorkspaceLifecycleService::new(
        lifecycle_repo,
        if active_runs.is_empty() {
            StaticRunActivity::none()
        } else {
            StaticRunActivity::with_active(active_runs)
        },
        Arc::new(Mutex::new(())),
    ));
    let history = Arc::new(ChatHistoryCoordinator::new(
        chat_repo.clone(),
        Arc::new(NoopDeps),
    ));
    let host_scope = Arc::new(HostVariableScopeCoordinator::new());
    let service = CharacterService::new(
        char_repo,
        chat_repo,
        Arc::new(NoopDeps),
        lifecycle,
        history.clone(),
    )
    .with_host_scope_coordinator(host_scope.clone());
    (service, host_scope, history)
}

#[tokio::test]
async fn delete_character_respects_active_agent_run_for_delete_chats_flag() {
    let char_repo = Arc::new(InMemoryCharacterRepo::default());
    char_repo.insert_card("Alice", r#"{"name":"Alice","data":{"name":"Alice"}}"#);
    let chat_repo = Arc::new(StubChatRepo::default());
    chat_repo.identities.lock().unwrap().insert(
        "Alice".to_string(),
        vec![CharacterChatIdentity {
            file_name: "chat-1.jsonl".to_string(),
            integrity: Some("integrity-alice-1".to_string()),
        }],
    );
    let lifecycle_repo = Arc::new(RecordingLifecycleRepo::default());
    let (service, host_scope, _history) = make_character_service(
        char_repo.clone(),
        chat_repo,
        lifecycle_repo.clone(),
        vec!["run-active".to_string()],
    );
    let rev_before = host_scope.current_scope_revision("character:Alice");

    // delete_chats = true MUST fail before mutating storage or advancing revisions.
    let err = service
        .delete_character(DeleteCharacterDto {
            name: "Alice".to_string(),
            delete_chats: true,
        })
        .await
        .expect_err("active agent run must reject delete_character(delete_chats: true)");
    assert!(matches!(
        err,
        ApplicationError::ValidationError(ref msg) if msg.contains("agent.workspace_in_use")
    ));
    assert!(char_repo.deleted.lock().unwrap().is_empty());
    assert_eq!(
        host_scope.current_scope_revision("character:Alice"),
        rev_before
    );
    assert!(lifecycle_repo.deleted_workspaces.lock().await.is_empty());

    // delete_chats = false MUST succeed and leave chat workspaces untouched.
    service
        .delete_character(DeleteCharacterDto {
            name: "Alice".to_string(),
            delete_chats: false,
        })
        .await
        .expect("delete_character(delete_chats: false) succeeds despite active run");
    assert_eq!(
        *char_repo.deleted.lock().unwrap(),
        vec![("Alice".to_string(), false)]
    );
    assert!(
        lifecycle_repo.deleted_workspaces.lock().await.is_empty(),
        "delete_chats: false must leave chat workspaces untouched"
    );
    assert!(
        host_scope.current_scope_revision("character:Alice") > rev_before,
        "delete_character must advance character scope revision"
    );
}

#[tokio::test(start_paused = true)]
async fn delete_character_advances_scope_revision_invalidates_history_and_deletes_workspaces() {
    let char_repo = Arc::new(InMemoryCharacterRepo::default());
    char_repo.insert_card("Alice", r#"{"name":"Alice","data":{"name":"Alice"}}"#);
    let chat_repo = Arc::new(StubChatRepo::default());
    chat_repo.identities.lock().unwrap().insert(
        "Alice".to_string(),
        vec![CharacterChatIdentity {
            file_name: "chat-1.jsonl".to_string(),
            integrity: Some("integrity-alice-1".to_string()),
        }],
    );
    let lifecycle_repo = Arc::new(RecordingLifecycleRepo::default());
    let (service, host_scope, history) = make_character_service(
        char_repo.clone(),
        chat_repo.clone(),
        lifecycle_repo.clone(),
        Vec::new(),
    );

    history
        .note_current_committed(
            ChatHistoryLocator::Character {
                character_id: "Alice".to_string(),
                file_name: "chat-1.jsonl".to_string(),
            },
            CurrentCommitReason::Mutation,
        )
        .await;
    history
        .note_current_committed(
            ChatHistoryLocator::Character {
                character_id: "Bob".to_string(),
                file_name: "chat-bob.jsonl".to_string(),
            },
            CurrentCommitReason::Mutation,
        )
        .await;

    let rev_before = host_scope.current_scope_revision("character:Alice");
    service
        .delete_character(DeleteCharacterDto {
            name: "Alice".to_string(),
            delete_chats: true,
        })
        .await
        .expect("delete inactive character");

    assert!(host_scope.current_scope_revision("character:Alice") > rev_before);
    let expected_workspace = workspace_id_for_stable_chat_id(
        &tt_domain::models::agent::AgentChatRef::Character {
            character_id: "Alice".to_string(),
            file_name: "chat-1.jsonl".to_string(),
        },
        "integrity-alice-1",
    )
    .unwrap();
    assert_eq!(
        lifecycle_repo.deleted_workspaces.lock().await.as_slice(),
        std::slice::from_ref(&expected_workspace)
    );

    // Start ChatHistoryCoordinator worker and confirm Alice's pending backup was invalidated while Bob's still runs.
    let cancel = CancellationToken::new();
    let worker = tokio::spawn(history.clone().run(cancel.clone()));
    let notified = chat_repo.backup_notified.notified();
    tokio::pin!(notified);
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(3)).await;
    tokio::time::timeout(Duration::from_secs(1), notified)
        .await
        .expect("Bob backup should run");
    tokio::time::advance(Duration::from_secs(600)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        *chat_repo.auto_backups.lock().unwrap(),
        vec![("Bob".to_string(), "chat-bob.jsonl".to_string())]
    );
    cancel.cancel();
    worker.await.expect("worker exits cleanly");
}

#[tokio::test]
async fn bulk_merge_enumerates_all_filters_dotted_path_and_isolates_per_card_failures() {
    let char_repo = Arc::new(InMemoryCharacterRepo::default());
    char_repo.insert_card(
        "Alice",
        r#"{"name":"Alice","data":{"name":"Alice","extensions":{"nested":{"flag":true}}}}"#,
    );
    char_repo.insert_card(
        "Bob",
        r#"{"name":"Bob","data":{"name":"Bob","extensions":{"other":1}}}"#,
    );
    char_repo.insert_card("Corrupt", "{not valid json");
    let (service, _, _) = make_character_service(
        char_repo.clone(),
        Arc::new(StubChatRepo::default()),
        Arc::new(RecordingLifecycleRepo::default()),
        Vec::new(),
    );

    let result = service
        .bulk_merge_character_card_data(BulkMergeCharacterCardDataDto {
            avatars: Vec::new(),
            data_json: r#"{"data":{"creator_notes":"bulk-updated"}}"#.to_string(),
            filter: Some(BulkMergeCharacterCardDataFilterDto {
                path: "data.extensions.nested.flag".to_string(),
            }),
        })
        .await
        .expect("bulk merge completes with isolated failures");

    assert_eq!(result.updated, vec!["Alice.png"]);
    assert_eq!(result.skipped, vec!["Bob.png"]);
    assert_eq!(result.failed, vec!["Corrupt.png"]);

    let alice_json: Value =
        serde_json::from_str(&char_repo.read_character_card_json("Alice").await.unwrap()).unwrap();
    assert_eq!(alice_json["data"]["creator_notes"], "bulk-updated");
    let bob_json: Value =
        serde_json::from_str(&char_repo.read_character_card_json("Bob").await.unwrap()).unwrap();
    assert!(bob_json["data"].get("creator_notes").is_none());
}

#[tokio::test]
async fn export_character_content_json_retries_conflicts_and_fails_after_four_consecutive_conflicts()
 {
    // 1. Succeeds when 3 conflicts precede a consistent 4th attempt.
    let retry_repo = Arc::new(InMemoryCharacterRepo::default());
    retry_repo.insert_card(
        "Alice",
        r#"{"name":"Alice","fav":true,"chat":"private-chat","data":{"name":"Alice","extensions":{"fav":true}}}"#,
    );
    retry_repo
        .export_conflicts_remaining
        .store(3, Ordering::Release);
    let (retry_service, _, _) = make_character_service(
        retry_repo.clone(),
        Arc::new(StubChatRepo::default()),
        Arc::new(RecordingLifecycleRepo::default()),
        Vec::new(),
    );

    let exported = retry_service
        .export_character_content(ExportCharacterContentDto {
            name: "Alice".to_string(),
            format: "json".to_string(),
        })
        .await
        .expect("export json should succeed on 4th attempt");
    assert_eq!(retry_repo.export_snapshot_reads.load(Ordering::Acquire), 4);
    assert_eq!(retry_repo.export_verify_calls.load(Ordering::Acquire), 4);
    let exported_json: Value = serde_json::from_slice(&exported.data).expect("valid json");
    assert_eq!(exported_json["name"], "Alice");
    assert_eq!(exported_json["fav"], false);
    assert!(exported_json.get("chat").is_none());

    // 2. Fails fast after 4 consecutive conflicts without retrying a 5th time.
    let conflict_repo = Arc::new(InMemoryCharacterRepo::default());
    conflict_repo.insert_card("Alice", r#"{"name":"Alice","data":{"name":"Alice"}}"#);
    conflict_repo
        .export_conflicts_remaining
        .store(10, Ordering::Release);
    let (conflict_service, _, _) = make_character_service(
        conflict_repo.clone(),
        Arc::new(StubChatRepo::default()),
        Arc::new(RecordingLifecycleRepo::default()),
        Vec::new(),
    );

    let err = conflict_service
        .export_character_content(ExportCharacterContentDto {
            name: "Alice".to_string(),
            format: "json".to_string(),
        })
        .await
        .expect_err("4 consecutive conflicts must fail fast");
    assert!(matches!(err, ApplicationError::Conflict(_)));
    assert_eq!(
        conflict_repo.export_snapshot_reads.load(Ordering::Acquire),
        4
    );
    assert_eq!(conflict_repo.export_verify_calls.load(Ordering::Acquire), 4);
}
