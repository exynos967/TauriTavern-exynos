use super::byte_reader_commands::ByteResource;
use std::sync::Arc;

use tauri::{AppHandle, Manager, ResourceId, Runtime, State, Webview};

use crate::app::AppState;
use crate::infrastructure::staging::validate_staged_path;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_dto::{
    ChatSearchResultDto, ImportCharacterChatsDto, PinnedCharacterChatDto, RenameChatDto,
    RestoreCharacterChatBackupDto,
};
use tt_application::dto::chat_history_dto::ChatHistoryLocator;
use tt_application::errors::ApplicationError;
use tt_contracts::chat::ChatBackupCatalogEntry;
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::chat_repository::{
    ChatPayloadChunk, ChatPayloadCursor, ChatPayloadTail,
};

const CHAT_BACKUP_DOWNLOAD_CHUNK_BYTES: usize = 512 * 1024;
const CHAT_PAYLOAD_READ_CHUNK_BYTES: usize = 4 * 1024 * 1024;

#[tauri::command]
pub async fn open_chat_payload_jsonl<R: Runtime>(
    target: ChatHistoryLocator,
    allow_not_found: bool,
    webview: Webview<R>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Option<ResourceId>, CommandError> {
    let reader = app_state
        .services
        .chat_commit_service
        .open_payload_jsonl(target, allow_not_found)
        .await?;
    Ok(reader.map(|reader| add_payload_reader(&webview, reader)))
}

#[tauri::command]
pub async fn open_chat_payload_json<R: Runtime>(
    target: ChatHistoryLocator,
    allow_not_found: bool,
    webview: Webview<R>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Option<ResourceId>, CommandError> {
    let reader = app_state
        .services
        .chat_commit_service
        .open_payload_json(target, allow_not_found)
        .await?;
    Ok(reader.map(|reader| add_payload_reader(&webview, reader)))
}

fn add_payload_reader<R: Runtime>(webview: &Webview<R>, reader: Box<dyn ByteReader>) -> ResourceId {
    webview
        .resources_table()
        .add(ByteResource::new(reader, CHAT_PAYLOAD_READ_CHUNK_BYTES))
}

#[tauri::command]
pub async fn chat_history_generation_started(
    locator: ChatHistoryLocator,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    app_state
        .services
        .chat_history_coordinator
        .generation_started(locator)
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn chat_history_generation_finished(
    locator: ChatHistoryLocator,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    app_state
        .services
        .chat_history_coordinator
        .generation_finished(locator)
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn rename_chat(
    dto: RenameChatDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<String, CommandError> {
    log_command(format!(
        "rename_chat {}/{} -> {}/{}",
        dto.character_name, dto.old_file_name, dto.character_name, dto.new_file_name
    ));

    app_state
        .services
        .chat_service
        .rename_chat(dto)
        .await
        .map_err(map_command_error("Failed to rename chat"))
}

#[tauri::command]
pub async fn delete_chat(
    character_name: String,
    file_name: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("delete_chat {}/{}", character_name, file_name));

    app_state
        .services
        .chat_service
        .delete_chat(&character_name, &file_name)
        .await
        .map_err(map_command_error(format!(
            "Failed to delete chat {}/{}",
            character_name, file_name
        )))
}

#[tauri::command]
pub async fn search_chats(
    query: String,
    character_filter: Option<String>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatSearchResultDto>, CommandError> {
    log_command(format!("search_chats {}", query));

    app_state
        .services
        .chat_service
        .search_chats(&query, character_filter.as_deref())
        .await
        .map_err(map_command_error("Failed to search chats"))
}

#[tauri::command]
pub async fn list_chat_summaries(
    character_filter: Option<String>,
    include_metadata: Option<bool>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatSearchResultDto>, CommandError> {
    log_command("list_chat_summaries");

    app_state
        .services
        .chat_service
        .list_chat_summaries(
            character_filter.as_deref(),
            include_metadata.unwrap_or(false),
        )
        .await
        .map_err(map_command_error("Failed to list chat summaries"))
}

#[tauri::command]
pub async fn list_recent_chat_summaries(
    character_filter: Option<String>,
    include_metadata: Option<bool>,
    max_entries: Option<usize>,
    pinned: Option<Vec<PinnedCharacterChatDto>>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatSearchResultDto>, CommandError> {
    log_command("list_recent_chat_summaries");
    let pinned = pinned.unwrap_or_default();
    let pinned_refs = pinned.into_iter().map(Into::into).collect::<Vec<_>>();

    app_state
        .services
        .chat_service
        .list_recent_chat_summaries(
            character_filter.as_deref(),
            include_metadata.unwrap_or(false),
            max_entries.unwrap_or(usize::MAX),
            &pinned_refs,
        )
        .await
        .map_err(map_command_error("Failed to list recent chat summaries"))
}

#[tauri::command]
pub async fn list_chat_backups(
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatSearchResultDto>, CommandError> {
    log_command("list_chat_backups");

    app_state
        .services
        .chat_service
        .list_chat_backups()
        .await
        .map_err(map_command_error("Failed to list chat backups"))
}

#[tauri::command]
pub async fn list_chat_backup_catalog(
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatBackupCatalogEntry>, CommandError> {
    log_command("list_chat_backup_catalog");

    app_state
        .services
        .chat_service
        .list_chat_backup_catalog()
        .await
        .map_err(map_command_error("Failed to list chat backup catalog"))
}

#[tauri::command]
pub async fn open_chat_backup_download(
    name: String,
    webview: Webview,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ResourceId, CommandError> {
    log_command(format!("open_chat_backup_download {}", name));

    let reader = app_state
        .services
        .chat_service
        .open_chat_backup_download(&name)
        .await
        .map_err(map_command_error("Failed to open chat backup download"))?;

    Ok(webview
        .resources_table()
        .add(ByteResource::new(reader, CHAT_BACKUP_DOWNLOAD_CHUNK_BYTES)))
}

#[tauri::command]
pub async fn restore_character_chat_backup(
    dto: RestoreCharacterChatBackupDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<String>, CommandError> {
    log_command(format!(
        "restore_character_chat_backup {} for {}",
        dto.backup_name, dto.character_name
    ));

    app_state
        .services
        .chat_service
        .restore_character_chat_backup(dto)
        .await
        .map_err(map_command_error("Failed to restore character chat backup"))
}

#[tauri::command]
pub async fn delete_chat_backup(
    name: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("delete_chat_backup {}", name));

    app_state
        .services
        .chat_service
        .delete_chat_backup(&name)
        .await
        .map_err(map_command_error("Failed to delete chat backup"))
}

#[tauri::command]
pub async fn get_chat_payload_tail(
    target: ChatHistoryLocator,
    max_lines: usize,
    allow_not_found: Option<bool>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatPayloadTail, CommandError> {
    log_command(format!("get_chat_payload_tail {target}"));

    let allow_not_found = allow_not_found.unwrap_or(false);
    let result = match &target {
        ChatHistoryLocator::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .get_chat_payload_tail_lines(character_id, file_name, max_lines)
                .await
        }
        ChatHistoryLocator::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .get_group_chat_payload_tail_lines(chat_id, max_lines)
                .await
        }
    };
    match result {
        Ok(result) => Ok(result),
        Err(ApplicationError::NotFound(_)) if allow_not_found => Ok(ChatPayloadTail {
            header: String::new(),
            lines: Vec::new(),
            cursor: ChatPayloadCursor {
                offset: 0,
                size: 0,
                modified_millis: 0,
            },
            has_more_before: false,
        }),
        Err(error) => Err(map_command_error(format!(
            "Failed to get chat payload tail {target}"
        ))(error)),
    }
}

#[tauri::command]
pub async fn get_chat_payload_before(
    target: ChatHistoryLocator,
    cursor: ChatPayloadCursor,
    max_lines: usize,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatPayloadChunk, CommandError> {
    log_command(format!("get_chat_payload_before {target}"));

    let result = match &target {
        ChatHistoryLocator::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .get_chat_payload_before_lines(character_id, file_name, cursor, max_lines)
                .await
        }
        ChatHistoryLocator::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .get_group_chat_payload_before_lines(chat_id, cursor, max_lines)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to get chat payload before {target}"
    )))
}

#[tauri::command]
pub async fn get_chat_payload_before_pages(
    target: ChatHistoryLocator,
    cursor: ChatPayloadCursor,
    max_lines: usize,
    max_pages: usize,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatPayloadChunk>, CommandError> {
    log_command(format!("get_chat_payload_before_pages {target}"));

    let result = match &target {
        ChatHistoryLocator::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .get_chat_payload_before_pages_lines(
                    character_id,
                    file_name,
                    cursor,
                    max_lines,
                    max_pages,
                )
                .await
        }
        ChatHistoryLocator::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .get_group_chat_payload_before_pages_lines(chat_id, cursor, max_lines, max_pages)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to get chat payload before pages {target}"
    )))
}

#[tauri::command]
pub async fn import_character_chats(
    app: AppHandle,
    dto: ImportCharacterChatsDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<String>, CommandError> {
    log_command(format!("import_character_chats {}", dto.character_name));
    validate_staged_path(&app, &dto.file_path).await?;

    app_state
        .services
        .chat_service
        .import_character_chats(dto)
        .await
        .map_err(map_command_error("Failed to import character chats"))
}
