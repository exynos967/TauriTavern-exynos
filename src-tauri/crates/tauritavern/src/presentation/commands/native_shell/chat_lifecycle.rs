use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tauri::State;
use uuid::Uuid;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::commands::native_shell::chat_window::extract_stable_chat_id;
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_history_dto::{ChatHistoryLocator, CurrentCommitReason};
use tt_application::errors::ApplicationError;
use tt_domain::models::chat_state::{chat_workspace_key, resolve_effective_state_id};
use tt_ports::repositories::chat_commit_repository::ChatCommitOperation;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkCharacterChatBranchDto {
    pub character_id: String,
    pub source_file_name: String,
    pub target_file_name: String,
    pub up_to_message_index: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkCharacterChatBranchResultDto {
    pub file_name: String,
    pub stable_chat_id: String,
    pub workspace_key: String,
    pub message_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_state_id: Option<String>,
    pub forked_state_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCharacterChatDto {
    pub character_id: String,
    #[serde(default)]
    pub character_name: Option<String>,
    pub file_name: String,
    #[serde(default)]
    pub user_name: Option<String>,
    #[serde(default)]
    pub first_mes: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCharacterChatResultDto {
    pub file_name: String,
    pub stable_chat_id: String,
    pub workspace_key: String,
    pub message_count: usize,
}

pub(crate) fn serialize_jsonl_chat(
    header: &Value,
    messages: &[Value],
) -> Result<Vec<u8>, CommandError> {
    let mut out = Vec::new();
    serde_json::to_writer(&mut out, header).map_err(|e| {
        CommandError::InternalServerError(format!("Failed to serialize chat header: {e}"))
    })?;
    for msg in messages {
        out.push(b'\n');
        serde_json::to_writer(&mut out, msg).map_err(|e| {
            CommandError::InternalServerError(format!("Failed to serialize chat message: {e}"))
        })?;
    }
    Ok(out)
}

pub(crate) async fn commit_jsonl_chat(
    app_state: &AppState,
    locator: ChatHistoryLocator,
    bytes: &[u8],
    force: bool,
    reason: CurrentCommitReason,
) -> Result<(), CommandError> {
    let commit = &app_state.services.library.chat_commit_service;
    let begin = commit
        .begin(
            locator,
            ChatCommitOperation::Payload {
                force,
                cold_source: None,
            },
        )
        .await
        .map_err(map_command_error("Failed to begin chat commit"))?;
    let expected_size = bytes.len() as u64;
    if let Err(err) = commit.append(&begin.session_id, 0, bytes).await {
        let _ = commit.abort(&begin.session_id).await;
        return Err(map_command_error("Failed to write chat commit bytes")(err));
    }
    if let Err(err) = commit
        .finish(&begin.session_id, expected_size, reason)
        .await
    {
        let _ = commit.abort(&begin.session_id).await;
        return Err(map_command_error("Failed to finish chat commit")(err));
    }
    Ok(())
}

async fn ensure_character_chat_absent(
    app_state: &AppState,
    character_id: &str,
    file_name: &str,
) -> Result<(), CommandError> {
    match app_state
        .services
        .library
        .chat_service
        .get_chat_payload(character_id, file_name)
        .await
    {
        Ok(_) => Err(CommandError::Conflict(format!(
            "Chat '{file_name}' already exists"
        ))),
        Err(ApplicationError::NotFound(_)) => Ok(()),
        Err(err) => Err(map_command_error(format!(
            "Failed to verify target chat '{file_name}'"
        ))(err)),
    }
}

/// Persists a genuine branched copy of a character chat truncated inclusively at
/// `up_to_message_index`. Enforces create-only semantics (`force: false` + explicit `NotFound`
/// check) and commits chat BEFORE migrating branch states (with compensating cleanup on error)
/// so conflicts can never overwrite existing chats or leave orphan state workspaces.
#[tauri::command]
pub async fn fork_character_chat_branch(
    dto: ForkCharacterChatBranchDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ForkCharacterChatBranchResultDto, CommandError> {
    let character_id = dto.character_id.trim();
    let source_file = dto.source_file_name.trim();
    let target_file = dto.target_file_name.trim();
    if character_id.is_empty() || source_file.is_empty() || target_file.is_empty() {
        return Err(CommandError::BadRequest(
            "characterId, sourceFileName, and targetFileName are required".to_string(),
        ));
    }
    if source_file == target_file {
        return Err(CommandError::BadRequest(
            "Branch targetFileName must differ from sourceFileName".to_string(),
        ));
    }
    log_command(format!(
        "fork_character_chat_branch {character_id}/{source_file} -> {target_file} @ {}",
        dto.up_to_message_index
    ));

    ensure_character_chat_absent(&app_state, character_id, target_file).await?;

    let payload = app_state
        .services
        .library
        .chat_service
        .get_chat_payload(character_id, source_file)
        .await
        .map_err(map_command_error(
            "Failed to read source chat for branch fork",
        ))?;
    let Some((source_header, source_messages)) = payload.split_first() else {
        return Err(CommandError::BadRequest(
            "Source chat is empty and cannot be forked".to_string(),
        ));
    };
    if dto.up_to_message_index >= source_messages.len() {
        return Err(CommandError::BadRequest(format!(
            "upToMessageIndex {} out of bounds (chat has {} messages)",
            dto.up_to_message_index,
            source_messages.len()
        )));
    }

    let source_stable_id =
        extract_stable_chat_id(source_header, &format!("{character_id}/{source_file}"));
    let source_workspace_key = chat_workspace_key("character", &source_stable_id);

    let new_stable_id = Uuid::new_v4().to_string();
    let target_workspace_key = chat_workspace_key("character", &new_stable_id);

    let mut forked_header = source_header.clone();
    if !forked_header.is_object() {
        forked_header = Value::Object(Map::new());
    }
    let header_obj = forked_header.as_object_mut().expect("object");
    let meta = header_obj
        .entry("chat_metadata")
        .or_insert_with(|| Value::Object(Map::new()));
    if !meta.is_object() {
        *meta = Value::Object(Map::new());
    }
    let meta_obj = meta.as_object_mut().expect("object");
    meta_obj.insert(
        "integrity".to_string(),
        Value::String(new_stable_id.clone()),
    );
    meta_obj.insert(
        "forked_from_chat".to_string(),
        Value::String(source_file.to_string()),
    );
    meta_obj.insert(
        "forked_from_message_id".to_string(),
        json!(dto.up_to_message_index),
    );

    let kept_messages: Vec<Value> = source_messages[..=dto.up_to_message_index].to_vec();
    let bytes = serialize_jsonl_chat(&forked_header, &kept_messages)?;

    commit_jsonl_chat(
        &app_state,
        ChatHistoryLocator::Character {
            character_id: character_id.to_string(),
            file_name: target_file.to_string(),
        },
        &bytes,
        false,
        CurrentCommitReason::Mutation,
    )
    .await?;

    let forked_state_count = match app_state
        .services
        .runtime
        .chat_state_service
        .fork_chat_states(&source_workspace_key, &target_workspace_key, &kept_messages)
        .await
    {
        Ok(count) => count,
        Err(err) => {
            let _ = app_state
                .services
                .library
                .chat_service
                .delete_chat(character_id, target_file)
                .await;
            return Err(map_command_error("Failed to fork chat branch states")(err));
        }
    };

    let active_state_id = resolve_effective_state_id(&kept_messages, None);

    Ok(ForkCharacterChatBranchResultDto {
        file_name: target_file.to_string(),
        stable_chat_id: new_stable_id,
        workspace_key: target_workspace_key,
        message_count: kept_messages.len(),
        active_state_id,
        forked_state_count,
    })
}

/// Creates and persists a brand-new character chat file with create-only (`force: false`)
/// conflict protection and a fresh `integrity` UUID.
#[tauri::command]
pub async fn create_character_chat(
    dto: CreateCharacterChatDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<CreateCharacterChatResultDto, CommandError> {
    let character_id = dto.character_id.trim();
    let file_name = dto.file_name.trim();
    if character_id.is_empty() || file_name.is_empty() {
        return Err(CommandError::BadRequest(
            "characterId and fileName are required".to_string(),
        ));
    }
    log_command(format!("create_character_chat {character_id}/{file_name}"));

    ensure_character_chat_absent(&app_state, character_id, file_name).await?;

    let stable_chat_id = Uuid::new_v4().to_string();
    let workspace_key = chat_workspace_key("character", &stable_chat_id);
    let char_name = dto
        .character_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(character_id);
    let user_name = dto
        .user_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("User");

    let header = json!({
        "user_name": user_name,
        "character_name": char_name,
        "chat_metadata": {
            "integrity": stable_chat_id,
        }
    });

    let mut messages = Vec::new();
    if let Some(greeting) = dto
        .first_mes
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        messages.push(json!({
            "name": char_name,
            "is_user": false,
            "is_system": false,
            "role": "assistant",
            "mes": greeting,
            "swipes": [greeting],
            "swipe_id": 0,
            "send_date": chrono::Utc::now().format("%Y-%m-%d %H:%M").to_string(),
            "extra": {},
        }));
    }

    let bytes = serialize_jsonl_chat(&header, &messages)?;
    commit_jsonl_chat(
        &app_state,
        ChatHistoryLocator::Character {
            character_id: character_id.to_string(),
            file_name: file_name.to_string(),
        },
        &bytes,
        false,
        CurrentCommitReason::Mutation,
    )
    .await?;

    Ok(CreateCharacterChatResultDto {
        file_name: file_name.to_string(),
        stable_chat_id,
        workspace_key,
        message_count: messages.len(),
    })
}
