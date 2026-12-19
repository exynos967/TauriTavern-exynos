use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tauri::{State, WebviewWindow};
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernChatMessagePatchDto, TavernChatMessagesOptionsDto,
    TavernCreateChatMessageDto, TavernFormatRegexRequestDto, TavernGenerateConfigDto,
    TavernGenerateRawConfigDto, TavernLorebookEntryFilterDto, TavernRegexQueryDto,
    TavernVariableOptionDto,
};
use tt_domain::models::regex_script::{RegexScript, RegexScriptScope};
use tt_domain::models::world_info::WorldEntry;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::commands::user_endpoint_access::ensure_user_endpoint_access;
use crate::presentation::errors::CommandError;

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TavernHelperRequest {
    // --- Branch-aware Variables ---
    GetVariables {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        option: TavernVariableOptionDto,
    },
    ReplaceVariables {
        #[serde(default)]
        context: TavernChatContextDto,
        variables: Map<String, Value>,
        #[serde(default)]
        option: TavernVariableOptionDto,
    },
    InsertOrAssignVariables {
        #[serde(default)]
        context: TavernChatContextDto,
        variables: Map<String, Value>,
        #[serde(default)]
        option: TavernVariableOptionDto,
    },
    DeleteVariable {
        #[serde(default)]
        context: TavernChatContextDto,
        path: String,
        #[serde(default)]
        option: TavernVariableOptionDto,
    },

    // --- WorldInfo / Lorebook ---
    GetLorebookNames,
    GetCharLorebooks {
        character_name: String,
    },
    GetLorebookEntries {
        book: String,
        #[serde(default)]
        filter: Option<TavernLorebookEntryFilterDto>,
    },
    SetLorebookEntries {
        book: String,
        entries: Vec<WorldEntry>,
    },
    CreateLorebookEntries {
        book: String,
        entries: Vec<WorldEntry>,
    },
    DeleteLorebookEntries {
        book: String,
        uids: Vec<i64>,
    },

    // --- Chat Messages ---
    GetChatMessages {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        range: String,
        #[serde(default)]
        options: TavernChatMessagesOptionsDto,
    },
    SetChatMessages {
        #[serde(default)]
        context: TavernChatContextDto,
        messages: Vec<TavernChatMessagePatchDto>,
    },
    CreateChatMessages {
        #[serde(default)]
        context: TavernChatContextDto,
        messages: Vec<TavernCreateChatMessageDto>,
    },
    DeleteChatMessages {
        #[serde(default)]
        context: TavernChatContextDto,
        ids: Vec<usize>,
    },
    GetLastMessageId {
        #[serde(default)]
        context: TavernChatContextDto,
    },

    // --- Regex ---
    GetTavernRegexes {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        query: TavernRegexQueryDto,
    },
    ReplaceTavernRegexes {
        #[serde(default)]
        context: TavernChatContextDto,
        scope: RegexScriptScope,
        regexes: Vec<RegexScript>,
    },
    FormatAsTavernRegexedString {
        #[serde(default)]
        context: TavernChatContextDto,
        request: TavernFormatRegexRequestDto,
    },

    // --- Concurrent Streaming Generation & Abort ---
    Generate {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        config: TavernGenerateConfigDto,
        #[serde(default)]
        locale: String,
    },
    GenerateRaw {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        config: TavernGenerateRawConfigDto,
        #[serde(default)]
        locale: String,
    },
    StopGenerationById {
        generation_id: String,
    },
    StopAllGeneration,

    // --- Thin `SillyTavern.getContext()` & High-Frequency `triggerSlash` ---
    GetContextSnapshot {
        #[serde(default)]
        context: TavernChatContextDto,
    },
    SubstituteParams {
        #[serde(default)]
        context: TavernChatContextDto,
        text: String,
    },
    TriggerSlash {
        #[serde(default)]
        context: TavernChatContextDto,
        command: String,
        #[serde(default)]
        locale: String,
    },
}

#[tauri::command]
pub async fn tavern_helper_handle(
    request: TavernHelperRequest,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.tavern_helper_service;
    fn to_val<T: serde::Serialize>(v: T) -> Result<Value, CommandError> {
        serde_json::to_value(v).map_err(|e| CommandError::InternalServerError(e.to_string()))
    }

    match request {
        TavernHelperRequest::GetVariables { context, option } => {
            log_command("tavern_helper_handle get_variables");
            to_val(
                service
                    .get_variables(&context, &option)
                    .await
                    .map_err(map_command_error("Failed to read TavernHelper variables"))?,
            )
        }
        TavernHelperRequest::ReplaceVariables {
            context,
            variables,
            option,
        } => {
            log_command("tavern_helper_handle replace_variables");
            to_val(
                service
                    .replace_variables(&context, variables, &option)
                    .await
                    .map_err(map_command_error(
                        "Failed to replace TavernHelper variables",
                    ))?,
            )
        }
        TavernHelperRequest::InsertOrAssignVariables {
            context,
            variables,
            option,
        } => {
            log_command("tavern_helper_handle insert_or_assign_variables");
            to_val(
                service
                    .insert_or_assign_variables(&context, variables, &option)
                    .await
                    .map_err(map_command_error(
                        "Failed to insert or assign TavernHelper variables",
                    ))?,
            )
        }
        TavernHelperRequest::DeleteVariable {
            context,
            path,
            option,
        } => {
            log_command("tavern_helper_handle delete_variable");
            to_val(
                service
                    .delete_variable(&context, &path, &option)
                    .await
                    .map_err(map_command_error("Failed to delete TavernHelper variable"))?,
            )
        }
        TavernHelperRequest::GetLorebookNames => {
            log_command("tavern_helper_handle get_lorebook_names");
            to_val(
                service
                    .get_lorebook_names()
                    .await
                    .map_err(map_command_error("Failed to list lorebooks"))?,
            )
        }
        TavernHelperRequest::GetCharLorebooks { character_name } => {
            log_command("tavern_helper_handle get_char_lorebooks");
            to_val(
                service
                    .get_char_lorebooks(&character_name)
                    .await
                    .map_err(map_command_error("Failed to read character lorebooks"))?,
            )
        }
        TavernHelperRequest::GetLorebookEntries { book, filter } => {
            log_command("tavern_helper_handle get_lorebook_entries");
            to_val(
                service
                    .get_lorebook_entries(&book, filter.as_ref())
                    .await
                    .map_err(map_command_error("Failed to read lorebook entries"))?,
            )
        }
        TavernHelperRequest::SetLorebookEntries { book, entries } => {
            log_command("tavern_helper_handle set_lorebook_entries");
            to_val(
                service
                    .set_lorebook_entries(&book, entries)
                    .await
                    .map_err(map_command_error("Failed to update lorebook entries"))?,
            )
        }
        TavernHelperRequest::CreateLorebookEntries { book, entries } => {
            log_command("tavern_helper_handle create_lorebook_entries");
            to_val(
                service
                    .create_lorebook_entries(&book, entries)
                    .await
                    .map_err(map_command_error("Failed to create lorebook entries"))?,
            )
        }
        TavernHelperRequest::DeleteLorebookEntries { book, uids } => {
            log_command("tavern_helper_handle delete_lorebook_entries");
            let deleted = service
                .delete_lorebook_entries(&book, uids)
                .await
                .map_err(map_command_error("Failed to delete lorebook entries"))?;
            Ok(json!({ "deleted": deleted }))
        }
        TavernHelperRequest::GetChatMessages {
            context,
            range,
            options,
        } => {
            log_command("tavern_helper_handle get_chat_messages");
            to_val(
                service
                    .get_chat_messages(&context, &range, &options)
                    .await
                    .map_err(map_command_error("Failed to read chat messages"))?,
            )
        }
        TavernHelperRequest::SetChatMessages { context, messages } => {
            log_command("tavern_helper_handle set_chat_messages");
            to_val(
                service
                    .set_chat_messages(&context, messages)
                    .await
                    .map_err(map_command_error("Failed to update chat messages"))?,
            )
        }
        TavernHelperRequest::CreateChatMessages { context, messages } => {
            log_command("tavern_helper_handle create_chat_messages");
            to_val(
                service
                    .create_chat_messages(&context, messages)
                    .await
                    .map_err(map_command_error("Failed to create chat messages"))?,
            )
        }
        TavernHelperRequest::DeleteChatMessages { context, ids } => {
            log_command("tavern_helper_handle delete_chat_messages");
            let deleted = service
                .delete_chat_messages(&context, ids)
                .await
                .map_err(map_command_error("Failed to delete chat messages"))?;
            Ok(json!({ "deleted": deleted }))
        }
        TavernHelperRequest::GetLastMessageId { context } => {
            log_command("tavern_helper_handle get_last_message_id");
            let id = service
                .get_last_message_id(&context)
                .await
                .map_err(map_command_error("Failed to get last message id"))?;
            Ok(json!({ "lastMessageId": id }))
        }
        TavernHelperRequest::GetTavernRegexes { context, query } => {
            log_command("tavern_helper_handle get_tavern_regexes");
            to_val(
                service
                    .get_tavern_regexes(&context, &query)
                    .await
                    .map_err(map_command_error("Failed to list TavernHelper regexes"))?,
            )
        }
        TavernHelperRequest::ReplaceTavernRegexes {
            context,
            scope,
            regexes,
        } => {
            log_command("tavern_helper_handle replace_tavern_regexes");
            to_val(
                service
                    .replace_tavern_regexes(&context, scope, regexes)
                    .await
                    .map_err(map_command_error("Failed to replace TavernHelper regexes"))?,
            )
        }
        TavernHelperRequest::FormatAsTavernRegexedString { context, request } => {
            log_command("tavern_helper_handle format_as_tavern_regexed_string");
            let formatted = service
                .format_as_tavern_regexed_string(&context, &request)
                .await
                .map_err(map_command_error("Failed to apply TavernHelper regexes"))?;
            Ok(json!({ "text": formatted }))
        }
        TavernHelperRequest::Generate {
            context,
            config,
            locale,
        } => {
            log_command("tavern_helper_handle generate");
            let (gen_id, should_stream, dto) = service
                .prepare_generate(&context, config)
                .await
                .map_err(map_command_error(
                    "Failed to prepare TavernHelper generation",
                ))?;
            let endpoint = app_state
                .services
                .chat_completion_service
                .resolve_generate_user_endpoint(&dto)?;
            ensure_user_endpoint_access(
                endpoint.as_ref(),
                &locale,
                &window,
                &app_state.services.user_endpoint_access_service,
            )
            .await?;
            to_val(
                service
                    .execute_prepared_generation(gen_id, should_stream, dto)
                    .await
                    .map_err(map_command_error("Failed to run TavernHelper generation"))?,
            )
        }
        TavernHelperRequest::GenerateRaw {
            context,
            config,
            locale,
        } => {
            log_command("tavern_helper_handle generate_raw");
            let (gen_id, should_stream, dto) = service
                .prepare_generate_raw(&context, config)
                .await
                .map_err(map_command_error(
                    "Failed to prepare TavernHelper raw generation",
                ))?;
            let endpoint = app_state
                .services
                .chat_completion_service
                .resolve_generate_user_endpoint(&dto)?;
            ensure_user_endpoint_access(
                endpoint.as_ref(),
                &locale,
                &window,
                &app_state.services.user_endpoint_access_service,
            )
            .await?;
            to_val(
                service
                    .execute_prepared_generation(gen_id, should_stream, dto)
                    .await
                    .map_err(map_command_error(
                        "Failed to run TavernHelper raw generation",
                    ))?,
            )
        }
        TavernHelperRequest::StopGenerationById { generation_id } => {
            log_command(format!(
                "tavern_helper_handle stop_generation_by_id {generation_id}"
            ));
            to_val(
                service
                    .stop_generation_by_id(&generation_id)
                    .await
                    .map_err(map_command_error("Failed to stop TavernHelper generation"))?,
            )
        }
        TavernHelperRequest::StopAllGeneration => {
            log_command("tavern_helper_handle stop_all_generation");
            to_val(
                service
                    .stop_all_generation()
                    .await
                    .map_err(map_command_error(
                        "Failed to stop all TavernHelper generations",
                    ))?,
            )
        }
        TavernHelperRequest::GetContextSnapshot { context } => {
            log_command("tavern_helper_handle get_context_snapshot");
            to_val(
                service
                    .get_context_snapshot(&context)
                    .await
                    .map_err(map_command_error(
                        "Failed to read TavernHelper context snapshot",
                    ))?,
            )
        }
        TavernHelperRequest::SubstituteParams { context, text } => {
            log_command("tavern_helper_handle substitute_params");
            let rendered =
                service
                    .substitute_params(&context, &text)
                    .await
                    .map_err(map_command_error(
                        "Failed to substitute TavernHelper macros",
                    ))?;
            Ok(json!({ "text": rendered }))
        }
        TavernHelperRequest::TriggerSlash {
            context,
            command,
            locale,
        } => {
            log_command("tavern_helper_handle trigger_slash");
            // Enforce endpoint authorization up-front when the slash pipeline includes `/gen` or `/genraw`.
            let parsed = tt_domain::slash_command::parse_slash_pipeline(&command)
                .map_err(CommandError::from)?;
            if parsed.stages.iter().any(|s| {
                matches!(
                    s.kind,
                    tt_domain::slash_command::SlashCommandKind::Gen
                        | tt_domain::slash_command::SlashCommandKind::GenRaw
                )
            }) {
                let (_, _, probe_dto) = service
                    .prepare_generate_raw(
                        &context,
                        TavernGenerateRawConfigDto {
                            user_input: Some("probe".to_string()),
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(map_command_error("Failed to validate generation endpoint"))?;
                let endpoint = app_state
                    .services
                    .chat_completion_service
                    .resolve_generate_user_endpoint(&probe_dto)?;
                ensure_user_endpoint_access(
                    endpoint.as_ref(),
                    &locale,
                    &window,
                    &app_state.services.user_endpoint_access_service,
                )
                .await?;
            }
            to_val(
                service
                    .trigger_slash(&context, &command)
                    .await
                    .map_err(map_command_error("Failed to execute slash command"))?,
            )
        }
    }
}
