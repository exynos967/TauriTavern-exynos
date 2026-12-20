use std::sync::Arc;

use tauri::{AppHandle, State};

use crate::app::AppState;
use crate::infrastructure::staging::validate_staged_path;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_dto::{
    ChatSearchResultDto, DeleteGroupChatDto, ImportGroupChatDto, PinnedGroupChatDto,
    RenameGroupChatDto, RestoreGroupChatBackupDto,
};

#[tauri::command]
pub async fn list_group_chat_summaries(
    chat_ids: Option<Vec<String>>,
    include_metadata: Option<bool>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatSearchResultDto>, CommandError> {
    log_command("list_group_chat_summaries");

    app_state
        .services
        .library
        .group_chat_service
        .list_group_chat_summaries(chat_ids.as_deref(), include_metadata.unwrap_or(false))
        .await
        .map_err(map_command_error("Failed to list group chat summaries"))
}

#[tauri::command]
pub async fn list_recent_group_chat_summaries(
    chat_ids: Option<Vec<String>>,
    include_metadata: Option<bool>,
    max_entries: Option<usize>,
    pinned: Option<Vec<PinnedGroupChatDto>>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatSearchResultDto>, CommandError> {
    log_command("list_recent_group_chat_summaries");
    let pinned_refs = pinned.unwrap_or_default();

    app_state
        .services
        .library
        .group_chat_service
        .list_recent_group_chat_summaries(
            chat_ids.as_deref(),
            include_metadata.unwrap_or(false),
            max_entries.unwrap_or(usize::MAX),
            &pinned_refs,
        )
        .await
        .map_err(map_command_error(
            "Failed to list recent group chat summaries",
        ))
}

#[tauri::command]
pub async fn search_group_chats(
    query: String,
    chat_ids: Option<Vec<String>>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatSearchResultDto>, CommandError> {
    log_command(format!("search_group_chats {}", query));

    app_state
        .services
        .library
        .group_chat_service
        .search_group_chats(&query, chat_ids.as_deref())
        .await
        .map_err(map_command_error("Failed to search group chats"))
}

#[tauri::command]
pub async fn delete_group_chat(
    dto: DeleteGroupChatDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("delete_group_chat {}", dto.id));

    app_state
        .services
        .library
        .group_chat_service
        .delete_group_chat(dto)
        .await
        .map_err(map_command_error("Failed to delete group chat payload"))
}

#[tauri::command]
pub async fn rename_group_chat(
    dto: RenameGroupChatDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<String, CommandError> {
    log_command(format!(
        "rename_group_chat {} -> {}",
        dto.old_file_name, dto.new_file_name
    ));

    app_state
        .services
        .library
        .group_chat_service
        .rename_group_chat(dto)
        .await
        .map_err(map_command_error("Failed to rename group chat payload"))
}

#[tauri::command]
pub async fn import_group_chat_payload(
    app: AppHandle,
    dto: ImportGroupChatDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<String, CommandError> {
    log_command("import_group_chat_payload");
    validate_staged_path(&app, &dto.file_path).await?;

    app_state
        .services
        .library
        .group_chat_service
        .import_group_chat(dto)
        .await
        .map_err(map_command_error("Failed to import group chat payload"))
}

#[tauri::command]
pub async fn restore_group_chat_backup(
    dto: RestoreGroupChatBackupDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<String, CommandError> {
    log_command(format!("restore_group_chat_backup {}", dto.backup_name));

    app_state
        .services
        .library
        .group_chat_service
        .restore_group_chat_backup(dto)
        .await
        .map_err(map_command_error("Failed to restore group chat backup"))
}
