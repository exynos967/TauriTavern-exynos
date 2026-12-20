use std::fmt::Display;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::run_command;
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

macro_rules! dispatch_chat_target {
    (
        $target:expr,
        $services:expr,
        $character_method:ident,
        $group_method:ident $(,)?
    ) => {
        match $target {
            ::tt_contracts::chat::ChatTarget::Character {
                character_id,
                file_name,
            } => {
                $services.library
                    .chat_service
                    .$character_method(character_id, file_name)
                    .await
            }
            ::tt_contracts::chat::ChatTarget::Group { chat_id } => {
                $services.library.group_chat_service.$group_method(chat_id).await
            }
        }
    };
    (
        $target:expr,
        $services:expr,
        $character_method:ident,
        $group_method:ident,
        $($arg:expr),+ $(,)?
    ) => {
        match $target {
            ::tt_contracts::chat::ChatTarget::Character {
                character_id,
                file_name,
            } => {
                $services.library
                    .chat_service
                    .$character_method(character_id, file_name, $($arg),+)
                    .await
            }
            ::tt_contracts::chat::ChatTarget::Group { chat_id } => {
                $services.library
                    .group_chat_service
                    .$group_method(chat_id, $($arg),+)
                    .await
            }
        }
    };
}
pub(super) use dispatch_chat_target;

async fn run_raw_chat<T: serde::Serialize, E, Fut>(
    cmd: impl AsRef<str>,
    ctx: impl AsRef<str>,
    fut: Fut,
) -> Result<Box<RawValue>, CommandError>
where
    E: Display + Into<CommandError>,
    Fut: Future<Output = Result<T, E>>,
{
    to_raw_value(&run_command(cmd, ctx, fut).await?)
}

#[tauri::command]
pub async fn chat_api_handle(
    request: ChatApiRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Box<RawValue>, CommandError> {
    let services = &app_state.services;

    match request {
        ChatApiRequest::GetSummary {
            target,
            include_metadata,
        } => {
            let include_metadata = include_metadata.unwrap_or(false);
            run_raw_chat(
                format!("chat_api_handle:get_summary {target}"),
                format!("Failed to get chat summary {target}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        get_character_chat_summary,
                        get_group_chat_summary,
                        include_metadata,
                    )
                },
            )
            .await
        }
        ChatApiRequest::GetCharacterIntegrity {
            character_name,
            file_name,
        } => {
            run_raw_chat(
                format!("chat_api_handle:get_character_integrity {character_name}/{file_name}"),
                format!("Failed to get chat identity {character_name}/{file_name}"),
                services
                    .library
                    .chat_service
                    .get_character_chat_integrity(&character_name, &file_name),
            )
            .await
        }
        ChatApiRequest::GetMetadata { target } => {
            run_command(
                format!("chat_api_handle:get_metadata {target}"),
                format!("Failed to get chat metadata {target}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        get_character_chat_metadata,
                        get_group_chat_metadata,
                    )
                },
            )
            .await
        }
        ChatApiRequest::GetStoreJson {
            target,
            namespace,
            key,
        } => {
            run_command(
                format!("chat_api_handle:get_store_json {target}:{namespace}/{key}"),
                format!("Failed to get chat store json {target}:{namespace}/{key}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        get_character_chat_store_json,
                        get_group_chat_store_json,
                        &namespace,
                        &key,
                    )
                },
            )
            .await
        }
        ChatApiRequest::SetStoreJson {
            target,
            namespace,
            key,
            value_json,
        } => {
            run_raw_chat(
                format!("chat_api_handle:set_store_json {target}:{namespace}/{key}"),
                format!("Failed to set chat store json {target}:{namespace}/{key}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        set_character_chat_store_json,
                        set_group_chat_store_json,
                        &namespace,
                        &key,
                        &value_json,
                    )
                },
            )
            .await
        }
        ChatApiRequest::UpdateStoreJson {
            target,
            namespace,
            key,
            value_json,
        } => {
            run_raw_chat(
                format!("chat_api_handle:update_store_json {target}:{namespace}/{key}"),
                format!("Failed to update chat store json {target}:{namespace}/{key}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        update_character_chat_store_json,
                        update_group_chat_store_json,
                        &namespace,
                        &key,
                        &value_json,
                    )
                },
            )
            .await
        }
        ChatApiRequest::RenameStoreKey {
            target,
            namespace,
            key,
            new_key,
        } => {
            run_raw_chat(
                format!("chat_api_handle:rename_store_key {target}:{namespace}/{key} -> {new_key}"),
                format!("Failed to rename chat store key {target}:{namespace}/{key} -> {new_key}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        rename_character_chat_store_key,
                        rename_group_chat_store_key,
                        &namespace,
                        &key,
                        &new_key,
                    )
                },
            )
            .await
        }
        ChatApiRequest::DeleteStoreJson {
            target,
            namespace,
            key,
        } => {
            run_raw_chat(
                format!("chat_api_handle:delete_store_json {target}:{namespace}/{key}"),
                format!("Failed to delete chat store json {target}:{namespace}/{key}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        delete_character_chat_store_json,
                        delete_group_chat_store_json,
                        &namespace,
                        &key,
                    )
                },
            )
            .await
        }
        ChatApiRequest::ListStoreKeys { target, namespace } => {
            run_raw_chat(
                format!("chat_api_handle:list_store_keys {target}:{namespace}"),
                format!("Failed to list chat store keys {target}:{namespace}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        list_character_chat_store_keys,
                        list_group_chat_store_keys,
                        &namespace,
                    )
                },
            )
            .await
        }
        ChatApiRequest::FindLastMessage { target, query } => {
            run_raw_chat(
                format!("chat_api_handle:find_last_message {target}"),
                format!("Failed to locate last chat message {target}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        find_last_character_chat_message,
                        find_last_group_chat_message,
                        query,
                    )
                },
            )
            .await
        }
        ChatApiRequest::SearchMessages { target, query } => {
            run_raw_chat(
                format!("chat_api_handle:search_messages {target}"),
                format!("Failed to search chat messages {target}"),
                async {
                    dispatch_chat_target!(
                        &target,
                        services,
                        search_character_chat_messages,
                        search_group_chat_messages,
                        query,
                    )
                },
            )
            .await
        }
    }
}
