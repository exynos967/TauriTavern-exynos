use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::errors::CommandError;
use tt_contracts::chat::ChatTarget;
use tt_ports::repositories::chat_repository::{ChatMessageSearchQuery, FindLastMessageQuery};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ChatApiRequest {
    #[serde(rename_all = "camelCase")]
    GetSummary {
        target: ChatTarget,
        include_metadata: Option<bool>,
    },
    #[serde(rename_all = "camelCase")]
    GetCharacterIntegrity {
        character_name: String,
        file_name: String,
    },
    GetMetadata {
        target: ChatTarget,
    },
    GetStoreJson {
        target: ChatTarget,
        namespace: String,
        key: String,
    },
    #[serde(rename_all = "camelCase")]
    SetStoreJson {
        target: ChatTarget,
        namespace: String,
        key: String,
        value_json: String,
    },
    #[serde(rename_all = "camelCase")]
    UpdateStoreJson {
        target: ChatTarget,
        namespace: String,
        key: String,
        value_json: String,
    },
    #[serde(rename_all = "camelCase")]
    RenameStoreKey {
        target: ChatTarget,
        namespace: String,
        key: String,
        new_key: String,
    },
    DeleteStoreJson {
        target: ChatTarget,
        namespace: String,
        key: String,
    },
    ListStoreKeys {
        target: ChatTarget,
        namespace: String,
    },
    FindLastMessage {
        target: ChatTarget,
        query: FindLastMessageQuery,
    },
    SearchMessages {
        target: ChatTarget,
        query: ChatMessageSearchQuery,
    },
}

fn to_raw_value<T: serde::Serialize>(value: &T) -> Result<Box<RawValue>, CommandError> {
    serde_json::value::to_raw_value(value).map_err(|error| {
        CommandError::InternalServerError(format!("Failed to serialize command response: {error}"))
    })
}

#[tauri::command]
pub async fn chat_api_handle(
    request: ChatApiRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Box<RawValue>, CommandError> {
    let chat = &app_state.services.chat_service;
    let group_chat = &app_state.services.group_chat_service;

    match request {
        ChatApiRequest::GetSummary {
            target,
            include_metadata,
        } => {
            log_command(format!("chat_api_handle:get_summary {target}"));
            let include_metadata = include_metadata.unwrap_or(false);
            let summary = match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.get_character_chat_summary(character_id, file_name, include_metadata)
                        .await
                }
                ChatTarget::Group { chat_id } => {
                    group_chat
                        .get_group_chat_summary(chat_id, include_metadata)
                        .await
                }
            }
            .map_err(map_command_error(format!(
                "Failed to get chat summary {target}"
            )))?;
            to_raw_value(&summary)
        }
        ChatApiRequest::GetCharacterIntegrity {
            character_name,
            file_name,
        } => {
            log_command(format!(
                "chat_api_handle:get_character_integrity {character_name}/{file_name}"
            ));
            let integrity = chat
                .get_character_chat_integrity(&character_name, &file_name)
                .await
                .map_err(map_command_error(format!(
                    "Failed to get chat identity {character_name}/{file_name}"
                )))?;
            to_raw_value(&integrity)
        }
        ChatApiRequest::GetMetadata { target } => {
            log_command(format!("chat_api_handle:get_metadata {target}"));
            match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.get_character_chat_metadata(character_id, file_name)
                        .await
                }
                ChatTarget::Group { chat_id } => group_chat.get_group_chat_metadata(chat_id).await,
            }
            .map_err(map_command_error(format!(
                "Failed to get chat metadata {target}"
            )))
        }
        ChatApiRequest::GetStoreJson {
            target,
            namespace,
            key,
        } => {
            log_command(format!(
                "chat_api_handle:get_store_json {target}:{namespace}/{key}"
            ));
            match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.get_character_chat_store_json(character_id, file_name, &namespace, &key)
                        .await
                }
                ChatTarget::Group { chat_id } => {
                    group_chat
                        .get_group_chat_store_json(chat_id, &namespace, &key)
                        .await
                }
            }
            .map_err(map_command_error(format!(
                "Failed to get chat store json {target}:{namespace}/{key}"
            )))
        }
        ChatApiRequest::SetStoreJson {
            target,
            namespace,
            key,
            value_json,
        } => {
            log_command(format!(
                "chat_api_handle:set_store_json {target}:{namespace}/{key}"
            ));
            match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.set_character_chat_store_json(
                        character_id,
                        file_name,
                        &namespace,
                        &key,
                        &value_json,
                    )
                    .await
                }
                ChatTarget::Group { chat_id } => {
                    group_chat
                        .set_group_chat_store_json(chat_id, &namespace, &key, &value_json)
                        .await
                }
            }
            .map_err(map_command_error(format!(
                "Failed to set chat store json {target}:{namespace}/{key}"
            )))?;
            to_raw_value(&())
        }
        ChatApiRequest::UpdateStoreJson {
            target,
            namespace,
            key,
            value_json,
        } => {
            log_command(format!(
                "chat_api_handle:update_store_json {target}:{namespace}/{key}"
            ));
            match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.update_character_chat_store_json(
                        character_id,
                        file_name,
                        &namespace,
                        &key,
                        &value_json,
                    )
                    .await
                }
                ChatTarget::Group { chat_id } => {
                    group_chat
                        .update_group_chat_store_json(chat_id, &namespace, &key, &value_json)
                        .await
                }
            }
            .map_err(map_command_error(format!(
                "Failed to update chat store json {target}:{namespace}/{key}"
            )))?;
            to_raw_value(&())
        }
        ChatApiRequest::RenameStoreKey {
            target,
            namespace,
            key,
            new_key,
        } => {
            log_command(format!(
                "chat_api_handle:rename_store_key {target}:{namespace}/{key} -> {new_key}"
            ));
            match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.rename_character_chat_store_key(
                        character_id,
                        file_name,
                        &namespace,
                        &key,
                        &new_key,
                    )
                    .await
                }
                ChatTarget::Group { chat_id } => {
                    group_chat
                        .rename_group_chat_store_key(chat_id, &namespace, &key, &new_key)
                        .await
                }
            }
            .map_err(map_command_error(format!(
                "Failed to rename chat store key {target}:{namespace}/{key} -> {new_key}"
            )))?;
            to_raw_value(&())
        }
        ChatApiRequest::DeleteStoreJson {
            target,
            namespace,
            key,
        } => {
            log_command(format!(
                "chat_api_handle:delete_store_json {target}:{namespace}/{key}"
            ));
            match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.delete_character_chat_store_json(character_id, file_name, &namespace, &key)
                        .await
                }
                ChatTarget::Group { chat_id } => {
                    group_chat
                        .delete_group_chat_store_json(chat_id, &namespace, &key)
                        .await
                }
            }
            .map_err(map_command_error(format!(
                "Failed to delete chat store json {target}:{namespace}/{key}"
            )))?;
            to_raw_value(&())
        }
        ChatApiRequest::ListStoreKeys { target, namespace } => {
            log_command(format!(
                "chat_api_handle:list_store_keys {target}:{namespace}"
            ));
            let keys = match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.list_character_chat_store_keys(character_id, file_name, &namespace)
                        .await
                }
                ChatTarget::Group { chat_id } => {
                    group_chat
                        .list_group_chat_store_keys(chat_id, &namespace)
                        .await
                }
            }
            .map_err(map_command_error(format!(
                "Failed to list chat store keys {target}:{namespace}"
            )))?;
            to_raw_value(&keys)
        }
        ChatApiRequest::FindLastMessage { target, query } => {
            log_command(format!("chat_api_handle:find_last_message {target}"));
            let found = match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.find_last_character_chat_message(character_id, file_name, query)
                        .await
                }
                ChatTarget::Group { chat_id } => {
                    group_chat
                        .find_last_group_chat_message(chat_id, query)
                        .await
                }
            }
            .map_err(map_command_error(format!(
                "Failed to locate last chat message {target}"
            )))?;
            to_raw_value(&found)
        }
        ChatApiRequest::SearchMessages { target, query } => {
            log_command(format!("chat_api_handle:search_messages {target}"));
            let hits = match &target {
                ChatTarget::Character {
                    character_id,
                    file_name,
                } => {
                    chat.search_character_chat_messages(character_id, file_name, query)
                        .await
                }
                ChatTarget::Group { chat_id } => {
                    group_chat.search_group_chat_messages(chat_id, query).await
                }
            }
            .map_err(map_command_error(format!(
                "Failed to search chat messages {target}"
            )))?;
            to_raw_value(&hits)
        }
    }
}
