use std::sync::Arc;

use serde_json::value::RawValue;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_dto::ChatSearchResultDto;
use tt_contracts::chat::ChatTarget;
use tt_ports::repositories::chat_repository::{
    ChatMessageSearchHit, ChatMessageSearchQuery, FindLastMessageQuery, LocatedChatMessage,
};

#[tauri::command]
pub async fn get_chat_summary(
    target: ChatTarget,
    include_metadata: Option<bool>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatSearchResultDto, CommandError> {
    log_command(format!("get_chat_summary {target}"));
    let include_metadata = include_metadata.unwrap_or(false);
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .get_character_chat_summary(character_id, file_name, include_metadata)
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .get_group_chat_summary(chat_id, include_metadata)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to get chat summary {target}"
    )))
}

#[tauri::command]
pub async fn get_character_chat_integrity(
    character_name: String,
    file_name: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Option<String>, CommandError> {
    log_command(format!(
        "get_character_chat_integrity {character_name}/{file_name}"
    ));

    app_state
        .services
        .chat_service
        .get_character_chat_integrity(&character_name, &file_name)
        .await
        .map_err(map_command_error(format!(
            "Failed to get chat identity {character_name}/{file_name}"
        )))
}

#[tauri::command]
pub async fn get_chat_metadata(
    target: ChatTarget,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Box<RawValue>, CommandError> {
    log_command(format!("get_chat_metadata {target}"));
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .get_character_chat_metadata(character_id, file_name)
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .get_group_chat_metadata(chat_id)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to get chat metadata {target}"
    )))
}

#[tauri::command]
pub async fn get_chat_store_json(
    target: ChatTarget,
    namespace: String,
    key: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Box<RawValue>, CommandError> {
    log_command(format!("get_chat_store_json {target}:{namespace}/{key}"));
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .get_character_chat_store_json(character_id, file_name, &namespace, &key)
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .get_group_chat_store_json(chat_id, &namespace, &key)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to get chat store json {target}:{namespace}/{key}"
    )))
}

#[tauri::command]
pub async fn set_chat_store_json(
    target: ChatTarget,
    namespace: String,
    key: String,
    value_json: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("set_chat_store_json {target}:{namespace}/{key}"));
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .set_character_chat_store_json(
                    character_id,
                    file_name,
                    &namespace,
                    &key,
                    &value_json,
                )
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .set_group_chat_store_json(chat_id, &namespace, &key, &value_json)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to set chat store json {target}:{namespace}/{key}"
    )))
}

#[tauri::command]
pub async fn update_chat_store_json(
    target: ChatTarget,
    namespace: String,
    key: String,
    value_json: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("update_chat_store_json {target}:{namespace}/{key}"));
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .update_character_chat_store_json(
                    character_id,
                    file_name,
                    &namespace,
                    &key,
                    &value_json,
                )
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .update_group_chat_store_json(chat_id, &namespace, &key, &value_json)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to update chat store json {target}:{namespace}/{key}"
    )))
}

#[tauri::command]
pub async fn rename_chat_store_key(
    target: ChatTarget,
    namespace: String,
    key: String,
    new_key: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!(
        "rename_chat_store_key {target}:{namespace}/{key} -> {new_key}"
    ));
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .rename_character_chat_store_key(
                    character_id,
                    file_name,
                    &namespace,
                    &key,
                    &new_key,
                )
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .rename_group_chat_store_key(chat_id, &namespace, &key, &new_key)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to rename chat store key {target}:{namespace}/{key} -> {new_key}"
    )))
}

#[tauri::command]
pub async fn delete_chat_store_json(
    target: ChatTarget,
    namespace: String,
    key: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("delete_chat_store_json {target}:{namespace}/{key}"));
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .delete_character_chat_store_json(character_id, file_name, &namespace, &key)
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .delete_group_chat_store_json(chat_id, &namespace, &key)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to delete chat store json {target}:{namespace}/{key}"
    )))
}

#[tauri::command]
pub async fn list_chat_store_keys(
    target: ChatTarget,
    namespace: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<String>, CommandError> {
    log_command(format!("list_chat_store_keys {target}:{namespace}"));
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .list_character_chat_store_keys(character_id, file_name, &namespace)
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .list_group_chat_store_keys(chat_id, &namespace)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to list chat store keys {target}:{namespace}"
    )))
}

#[tauri::command]
pub async fn find_last_chat_message(
    target: ChatTarget,
    query: FindLastMessageQuery,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Option<LocatedChatMessage>, CommandError> {
    log_command(format!("find_last_chat_message {target}"));
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .find_last_character_chat_message(character_id, file_name, query)
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .find_last_group_chat_message(chat_id, query)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to locate last chat message {target}"
    )))
}

#[tauri::command]
pub async fn search_chat_messages(
    target: ChatTarget,
    query: ChatMessageSearchQuery,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ChatMessageSearchHit>, CommandError> {
    log_command(format!("search_chat_messages {target}"));
    let result = match &target {
        ChatTarget::Character {
            character_id,
            file_name,
        } => {
            app_state
                .services
                .chat_service
                .search_character_chat_messages(character_id, file_name, query)
                .await
        }
        ChatTarget::Group { chat_id } => {
            app_state
                .services
                .group_chat_service
                .search_group_chat_messages(chat_id, query)
                .await
        }
    };
    result.map_err(map_command_error(format!(
        "Failed to search chat messages {target}"
    )))
}
