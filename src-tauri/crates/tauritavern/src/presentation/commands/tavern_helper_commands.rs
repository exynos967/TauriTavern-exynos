use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tauri::{State, WebviewWindow};
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernChatMessagePatchDto, TavernChatMessagesOptionsDto,
    TavernCreateChatMessageDto, TavernFormatRegexRequestDto, TavernGenerateConfigDto,
    TavernGenerateRawConfigDto, TavernLorebookEntryFilterDto, TavernLorebookEntryInputDto,
    TavernRegexQueryDto, TavernScriptUpsertDto, TavernVariableOptionDto,
};
use tt_domain::models::regex_script::{RegexScript, RegexScriptScope};
use tt_domain::models::script::{
    ScriptButton, ScriptKey, ScriptScopeKind, apply_exported_scripts_to_extensions,
};

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::commands::script_approval::{
    ensure_script_approval_consent, verify_script_approval_target,
};
use crate::presentation::commands::user_endpoint_access::ensure_user_endpoint_access;
use crate::presentation::errors::CommandError;

#[derive(Debug, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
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
    InsertVariables {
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

    // --- WorldInfo / Lorebook (v3 & v4) ---
    GetLorebookNames,
    GetGlobalWorldbookNames,
    RebindGlobalWorldbooks {
        names: Vec<String>,
    },
    GetCharLorebooks {
        character_name: String,
    },
    RebindCharWorldbooks {
        character_name: String,
        #[serde(default)]
        primary: Option<String>,
        #[serde(default)]
        additional: Vec<String>,
    },
    GetChatWorldbookName {
        #[serde(default)]
        context: TavernChatContextDto,
    },
    RebindChatWorldbook {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        worldbook_name: Option<String>,
    },
    GetOrCreateChatWorldbook {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        worldbook_name: Option<String>,
    },
    CreateWorldbook {
        book: String,
        #[serde(default)]
        entries: Vec<TavernLorebookEntryInputDto>,
    },
    CreateOrReplaceWorldbook {
        book: String,
        #[serde(default)]
        entries: Vec<TavernLorebookEntryInputDto>,
    },
    DeleteWorldbook {
        book: String,
    },
    ReplaceWorldbook {
        book: String,
        #[serde(default)]
        entries: Vec<TavernLorebookEntryInputDto>,
    },
    GetLorebookEntries {
        book: String,
        #[serde(default)]
        filter: Option<TavernLorebookEntryFilterDto>,
    },
    SetLorebookEntries {
        book: String,
        entries: Vec<TavernLorebookEntryInputDto>,
    },
    CreateLorebookEntries {
        book: String,
        entries: Vec<TavernLorebookEntryInputDto>,
    },
    DeleteLorebookEntries {
        book: String,
        uids: Vec<i64>,
    },

    // --- Preset & Character ---
    GetPreset {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        preset_name: Option<String>,
    },
    ReplacePreset {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        preset_name: Option<String>,
        preset: Value,
    },
    GetCharacter {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        character_name: Option<String>,
    },
    ReplaceCharacter {
        #[serde(default)]
        context: TavernChatContextDto,
        #[serde(default)]
        character_name: Option<String>,
        character: Value,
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

    // --- Scoped Background Scripts & Action Buttons (SQLite v7) ---
    ListActiveScripts {
        #[serde(default)]
        context: TavernChatContextDto,
    },
    ListScopeScripts {
        scope: ScriptScopeKind,
        #[serde(default)]
        owner_id: String,
    },
    UpsertScript {
        script: TavernScriptUpsertDto,
    },
    ReplaceScopeScripts {
        scope: ScriptScopeKind,
        #[serde(default)]
        owner_id: String,
        scripts: Vec<TavernScriptUpsertDto>,
        /// When set (unprivileged sandbox writeback of sanitized trees), preserves existing
        /// persisted `data_json` for every script in `(scope, owner_id)` except this caller ID
        /// inside the single SQLite transaction (P1-R5-03).
        #[serde(default)]
        preserve_foreign_data_except_script_id: Option<String>,
    },
    DeleteScript {
        scope: ScriptScopeKind,
        #[serde(default)]
        owner_id: String,
        id: String,
    },
    ApproveScript {
        scope: ScriptScopeKind,
        #[serde(default)]
        owner_id: String,
        id: String,
        expected_sha256: String,
        #[serde(default)]
        locale: String,
    },
    RevokeScriptApproval {
        scope: ScriptScopeKind,
        #[serde(default)]
        owner_id: String,
        id: String,
    },
    UpdateScriptButtons {
        scope: ScriptScopeKind,
        #[serde(default)]
        owner_id: String,
        id: String,
        buttons: Vec<ScriptButton>,
    },
    ExportScopeScripts {
        scope: ScriptScopeKind,
        #[serde(default)]
        owner_id: String,
    },
    SanitizePresetForExport {
        preset_name: String,
        preset: Value,
    },
}

#[tauri::command]
pub async fn tavern_helper_handle(
    request: TavernHelperRequest,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.runtime.tavern_helper_service;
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
        TavernHelperRequest::InsertVariables {
            context,
            variables,
            option,
        } => {
            log_command("tavern_helper_handle insert_variables");
            to_val(
                service
                    .insert_variables(&context, variables, &option)
                    .await
                    .map_err(map_command_error("Failed to insert TavernHelper variables"))?,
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
        TavernHelperRequest::GetGlobalWorldbookNames => {
            log_command("tavern_helper_handle get_global_worldbook_names");
            to_val(
                service
                    .get_global_worldbook_names()
                    .await
                    .map_err(map_command_error("Failed to read global worldbooks"))?,
            )
        }
        TavernHelperRequest::RebindGlobalWorldbooks { names } => {
            log_command("tavern_helper_handle rebind_global_worldbooks");
            to_val(
                service
                    .rebind_global_worldbooks(names)
                    .await
                    .map_err(map_command_error("Failed to rebind global worldbooks"))?,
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
        TavernHelperRequest::RebindCharWorldbooks {
            character_name,
            primary,
            additional,
        } => {
            log_command("tavern_helper_handle rebind_char_worldbooks");
            to_val(
                service
                    .rebind_char_worldbooks(&character_name, primary, additional)
                    .await
                    .map_err(map_command_error("Failed to rebind character worldbooks"))?,
            )
        }
        TavernHelperRequest::GetChatWorldbookName { context } => {
            log_command("tavern_helper_handle get_chat_worldbook_name");
            to_val(
                service
                    .get_chat_worldbook_name(&context)
                    .await
                    .map_err(map_command_error("Failed to read chat worldbook"))?,
            )
        }
        TavernHelperRequest::RebindChatWorldbook {
            context,
            worldbook_name,
        } => {
            log_command("tavern_helper_handle rebind_chat_worldbook");
            to_val(
                service
                    .rebind_chat_worldbook(&context, worldbook_name)
                    .await
                    .map_err(map_command_error("Failed to rebind chat worldbook"))?,
            )
        }
        TavernHelperRequest::GetOrCreateChatWorldbook {
            context,
            worldbook_name,
        } => {
            log_command("tavern_helper_handle get_or_create_chat_worldbook");
            to_val(
                service
                    .get_or_create_chat_worldbook(&context, worldbook_name)
                    .await
                    .map_err(map_command_error("Failed to get or create chat worldbook"))?,
            )
        }
        TavernHelperRequest::CreateWorldbook { book, entries } => {
            log_command("tavern_helper_handle create_worldbook");
            to_val(
                service
                    .create_worldbook(&book, entries)
                    .await
                    .map_err(map_command_error("Failed to create worldbook"))?,
            )
        }
        TavernHelperRequest::CreateOrReplaceWorldbook { book, entries } => {
            log_command("tavern_helper_handle create_or_replace_worldbook");
            to_val(
                service
                    .create_or_replace_worldbook(&book, entries)
                    .await
                    .map_err(map_command_error("Failed to create or replace worldbook"))?,
            )
        }
        TavernHelperRequest::DeleteWorldbook { book } => {
            log_command("tavern_helper_handle delete_worldbook");
            let deleted = service
                .delete_worldbook(&book)
                .await
                .map_err(map_command_error("Failed to delete worldbook"))?;
            Ok(json!({ "deleted": deleted }))
        }
        TavernHelperRequest::ReplaceWorldbook { book, entries } => {
            log_command("tavern_helper_handle replace_worldbook");
            to_val(
                service
                    .replace_worldbook(&book, entries)
                    .await
                    .map_err(map_command_error("Failed to replace worldbook"))?,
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
        TavernHelperRequest::GetPreset {
            context,
            preset_name,
        } => {
            log_command("tavern_helper_handle get_preset");
            to_val(
                service
                    .get_preset(&context, preset_name.as_deref())
                    .await
                    .map_err(map_command_error("Failed to get preset"))?,
            )
        }
        TavernHelperRequest::ReplacePreset {
            context,
            preset_name,
            preset,
        } => {
            log_command("tavern_helper_handle replace_preset");
            to_val(
                service
                    .replace_preset(&context, preset_name.as_deref(), preset)
                    .await
                    .map_err(map_command_error("Failed to replace preset"))?,
            )
        }
        TavernHelperRequest::GetCharacter {
            context,
            character_name,
        } => {
            log_command("tavern_helper_handle get_character");
            to_val(
                service
                    .get_character(&context, character_name.as_deref())
                    .await
                    .map_err(map_command_error("Failed to get character"))?,
            )
        }
        TavernHelperRequest::ReplaceCharacter {
            context,
            character_name,
            character,
        } => {
            log_command("tavern_helper_handle replace_character");
            to_val(
                service
                    .replace_character(&context, character_name.as_deref(), character)
                    .await
                    .map_err(map_command_error("Failed to replace character"))?,
            )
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
            // Compile without committing side effects first so provider endpoint authorization
            // ALWAYS completes before any variable/state mutation is persisted (P1-R3-11).
            let prepared =
                service
                    .prepare_generate(&context, config)
                    .await
                    .map_err(map_command_error(
                        "Failed to prepare TavernHelper generation",
                    ))?;
            let endpoint = app_state
                .services
                .providers
                .chat_completion_service
                .resolve_generate_user_endpoint(&prepared.request_dto)?;
            ensure_user_endpoint_access(
                endpoint.as_ref(),
                &locale,
                &window,
                &app_state.services.platform.user_endpoint_access_service,
            )
            .await?;
            to_val(
                service
                    .commit_and_execute_prepared_generation(prepared)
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
                .providers
                .chat_completion_service
                .resolve_generate_user_endpoint(&dto)?;
            ensure_user_endpoint_access(
                endpoint.as_ref(),
                &locale,
                &window,
                &app_state.services.platform.user_endpoint_access_service,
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
            // Authorize the EXACT prepared generation DTO for each `/gen` or `/genraw` stage
            // BEFORE committing variable side effects or executing the provider call (P1-R4-11).
            let chat_completion_service =
                app_state.services.providers.chat_completion_service.clone();
            let endpoint_access_service = app_state
                .services
                .platform
                .user_endpoint_access_service
                .clone();
            let window_ref = window.clone();
            let locale_ref = locale.clone();
            to_val(
                service
                    .trigger_slash_with_authorizer(&context, &command, move |dto| {
                        let chat_completion_service = chat_completion_service.clone();
                        let endpoint_access_service = endpoint_access_service.clone();
                        let window_ref = window_ref.clone();
                        let locale_ref = locale_ref.clone();
                        async move {
                            let endpoint =
                                chat_completion_service.resolve_generate_user_endpoint(&dto)?;
                            ensure_user_endpoint_access(
                                endpoint.as_ref(),
                                &locale_ref,
                                &window_ref,
                                &endpoint_access_service,
                            )
                            .await
                            .map_err(|err| {
                                tt_application::errors::ApplicationError::ValidationError(
                                    err.to_string(),
                                )
                            })
                        }
                    })
                    .await
                    .map_err(map_command_error("Failed to execute slash command"))?,
            )
        }
        TavernHelperRequest::ListActiveScripts { context } => {
            log_command("tavern_helper_handle list_active_scripts");
            let char_ref = context
                .character_id
                .as_deref()
                .or(context.character_name.as_deref());
            to_val(
                app_state
                    .services
                    .library
                    .script_service
                    .list_active_scripts(context.preset_name.as_deref(), char_ref)
                    .await
                    .map_err(map_command_error(
                        "Failed to list active TavernHelper scripts",
                    ))?,
            )
        }
        TavernHelperRequest::ListScopeScripts { scope, owner_id } => {
            log_command("tavern_helper_handle list_scope_scripts");
            to_val(
                app_state
                    .services
                    .library
                    .script_service
                    .list_scope_scripts(scope, &owner_id)
                    .await
                    .map_err(map_command_error(
                        "Failed to list scoped TavernHelper scripts",
                    ))?,
            )
        }
        TavernHelperRequest::UpsertScript { script } => {
            log_command("tavern_helper_handle upsert_script");
            let now_ms = chrono::Utc::now().timestamp_millis();
            to_val(
                app_state
                    .services
                    .library
                    .script_service
                    .upsert_script(script.into_record(now_ms))
                    .await
                    .map_err(map_command_error("Failed to save TavernHelper script"))?,
            )
        }
        TavernHelperRequest::ReplaceScopeScripts {
            scope,
            owner_id,
            scripts,
            preserve_foreign_data_except_script_id,
        } => {
            log_command("tavern_helper_handle replace_scope_scripts");
            let now_ms = chrono::Utc::now().timestamp_millis();
            let records = scripts.into_iter().map(|s| s.into_record(now_ms)).collect();
            to_val(
                app_state
                    .services
                    .library
                    .script_service
                    .replace_scope_scripts_with_data_guard(
                        scope,
                        &owner_id,
                        records,
                        preserve_foreign_data_except_script_id.as_deref(),
                    )
                    .await
                    .map_err(map_command_error(
                        "Failed to replace scoped TavernHelper scripts",
                    ))?,
            )
        }
        TavernHelperRequest::DeleteScript {
            scope,
            owner_id,
            id,
        } => {
            log_command("tavern_helper_handle delete_script");
            let key = ScriptKey::new(scope, owner_id, id)
                .map_err(map_command_error("Invalid script key for delete"))?;
            let deleted_count = app_state
                .services
                .library
                .script_service
                .delete_script(&key)
                .await
                .map_err(map_command_error("Failed to delete TavernHelper script"))?;
            Ok(json!({ "deleted": deleted_count > 0, "deletedCount": deleted_count }))
        }
        TavernHelperRequest::ApproveScript {
            scope,
            owner_id,
            id,
            expected_sha256,
            locale,
        } => {
            log_command("tavern_helper_handle approve_script");
            let key = ScriptKey::new(scope, owner_id, id)
                .map_err(map_command_error("Invalid script key for approve"))?;
            let script_service = &app_state.services.library.script_service;
            let current = script_service
                .get_script(&key)
                .await
                .map_err(map_command_error(
                    "Failed to load TavernHelper script metadata for approval",
                ))?;
            let (record, normalized_sha) =
                verify_script_approval_target(current, &key, &expected_sha256)?;
            ensure_script_approval_consent(&window, &locale, &record).await?;
            to_val(
                script_service
                    .approve_script(&key, &normalized_sha)
                    .await
                    .map_err(map_command_error("Failed to approve TavernHelper script"))?,
            )
        }
        TavernHelperRequest::RevokeScriptApproval {
            scope,
            owner_id,
            id,
        } => {
            log_command("tavern_helper_handle revoke_script_approval");
            let key = ScriptKey::new(scope, owner_id, id)
                .map_err(map_command_error("Invalid script key for revoke"))?;
            to_val(
                app_state
                    .services
                    .library
                    .script_service
                    .revoke_script_approval(&key)
                    .await
                    .map_err(map_command_error(
                        "Failed to revoke TavernHelper script approval",
                    ))?,
            )
        }
        TavernHelperRequest::UpdateScriptButtons {
            scope,
            owner_id,
            id,
            buttons,
        } => {
            log_command("tavern_helper_handle update_script_buttons");
            let key = ScriptKey::new(scope, owner_id, id)
                .map_err(map_command_error("Invalid script key for update buttons"))?;
            to_val(
                app_state
                    .services
                    .library
                    .script_service
                    .update_script_buttons(&key, buttons)
                    .await
                    .map_err(map_command_error(
                        "Failed to update TavernHelper script buttons",
                    ))?,
            )
        }
        TavernHelperRequest::ExportScopeScripts { scope, owner_id } => {
            log_command("tavern_helper_handle export_scope_scripts");
            app_state
                .services
                .library
                .script_service
                .export_scope_scripts(scope, &owner_id)
                .await
                .map_err(map_command_error("Failed to export TavernHelper scripts"))
        }
        TavernHelperRequest::SanitizePresetForExport {
            preset_name,
            mut preset,
        } => {
            log_command("tavern_helper_handle sanitize_preset_for_export");
            let exported_scripts = app_state
                .services
                .library
                .script_service
                .export_scope_scripts(ScriptScopeKind::Preset, &preset_name)
                .await
                .map_err(map_command_error(
                    "Failed to export privacy-filtered preset scripts",
                ))?;
            if let Some(obj) = preset.as_object_mut() {
                let mut ext_map = obj
                    .get("extensions")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                apply_exported_scripts_to_extensions(&mut ext_map, &exported_scripts);
                if ext_map.is_empty() {
                    obj.remove("extensions");
                } else {
                    obj.insert("extensions".to_string(), Value::Object(ext_map));
                }
            }
            Ok(preset)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tt_contracts::tavern_helper::TavernVariableScopeDto;
    use tt_domain::models::world_info::SelectiveLogic;

    use super::TavernHelperRequest;

    #[test]
    fn deserializes_all_24_frontend_wire_actions_and_community_snake_case_payloads() {
        // Exact camelCase wire shapes emitted by `src/tauri/main/api/tavern-helper.js`,
        // including `characterName` and `generationId`.
        let get_char_books: TavernHelperRequest = serde_json::from_value(json!({
            "action": "get_char_lorebooks",
            "characterName": "Alice"
        }))
        .expect("get_char_lorebooks must deserialize camelCase characterName");
        assert!(matches!(
            get_char_books,
            TavernHelperRequest::GetCharLorebooks { ref character_name } if character_name == "Alice"
        ));

        let stop_by_id: TavernHelperRequest = serde_json::from_value(json!({
            "action": "stop_generation_by_id",
            "generationId": "gen_card_42"
        }))
        .expect("stop_generation_by_id must deserialize camelCase generationId");
        assert!(matches!(
            stop_by_id,
            TavernHelperRequest::StopGenerationById { ref generation_id } if generation_id == "gen_card_42"
        ));

        // Community snake_case `generate` & `generate_raw` payloads.
        let gen_req: TavernHelperRequest = serde_json::from_value(json!({
            "action": "generate",
            "context": { "character_name": "Alice", "stable_chat_id": "int-1", "swipe_id": 1 },
            "config": {
                "generation_id": "g_snake",
                "user_input": "Hello",
                "should_stream": true,
                "max_chat_history": 12,
                "preset_name": "Default"
            },
            "locale": "zh-CN"
        }))
        .expect("generate snake_case config");
        match gen_req {
            TavernHelperRequest::Generate {
                context, config, ..
            } => {
                assert_eq!(context.character_name.as_deref(), Some("Alice"));
                assert_eq!(context.stable_chat_id.as_deref(), Some("int-1"));
                assert_eq!(context.swipe_id, Some(1));
                assert_eq!(config.generation_id.as_deref(), Some("g_snake"));
                assert_eq!(config.user_input.as_deref(), Some("Hello"));
                assert!(config.should_stream);
                assert_eq!(config.max_chat_history, Some(12));
                assert_eq!(config.preset_name.as_deref(), Some("Default"));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let gen_raw_req: TavernHelperRequest = serde_json::from_value(json!({
            "action": "generate_raw",
            "context": {},
            "config": {
                "should_stream": true,
                "user_input": "Summarize",
                "ordered_prompts": [{ "role": "system", "content": "Be brief." }]
            }
        }))
        .expect("generate_raw snake_case config");
        match gen_raw_req {
            TavernHelperRequest::GenerateRaw { config, .. } => {
                assert!(config.should_stream);
                assert_eq!(config.user_input.as_deref(), Some("Summarize"));
                assert_eq!(config.ordered_prompts.len(), 1);
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        // Community snake_case message & variable & regex payloads.
        let var_req: TavernHelperRequest = serde_json::from_value(json!({
            "action": "get_variables",
            "context": {},
            "option": { "type": "message", "message_id": 2, "swipe_id": 1 }
        }))
        .expect("get_variables snake_case option");
        match var_req {
            TavernHelperRequest::GetVariables { option, .. } => {
                assert_eq!(option.scope, TavernVariableScopeDto::Message);
                assert_eq!(option.message_id, Some(2));
                assert_eq!(option.swipe_id, Some(1));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let set_msg_req: TavernHelperRequest = serde_json::from_value(json!({
            "action": "set_chat_messages",
            "context": {},
            "messages": [{ "message_id": 0, "message": "Edited", "is_hidden": true, "swipe_id": 1 }]
        }))
        .expect("set_chat_messages snake_case");
        match set_msg_req {
            TavernHelperRequest::SetChatMessages { messages, .. } => {
                assert_eq!(messages[0].message_id, 0);
                assert_eq!(messages[0].is_hidden, Some(true));
                assert_eq!(messages[0].swipe_id, Some(1));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let create_msg_req: TavernHelperRequest = serde_json::from_value(json!({
            "action": "create_chat_messages",
            "context": {},
            "messages": [{ "role": "user", "message": "Hi", "is_hidden": true, "insert_at": 0 }]
        }))
        .expect("create_chat_messages snake_case");
        match create_msg_req {
            TavernHelperRequest::CreateChatMessages { messages, .. } => {
                assert!(messages[0].is_hidden);
                assert_eq!(messages[0].insert_at, Some(0));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        // Minimal partial card lorebook entries (create + set) & ST field aliases.
        let create_lb: TavernHelperRequest = serde_json::from_value(json!({
            "action": "create_lorebook_entries",
            "book": "Chronicle",
            "entries": [
                { "comment": "Vault", "keys": ["vault"], "content": "Hidden gold" },
                { "name": "Gate", "key": ["gate"], "keysecondary": ["key"], "order": 42, "disable": true, "selectiveLogic": 2, "content": "Locked gate" }
            ]
        }))
        .expect("create_lorebook_entries minimal card entries");
        match create_lb {
            TavernHelperRequest::CreateLorebookEntries { entries, .. } => {
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].comment.as_deref(), Some("Vault"));
                assert_eq!(entries[0].keys.as_deref(), Some(&["vault".to_string()][..]));
                assert_eq!(entries[1].comment.as_deref(), Some("Gate"));
                assert_eq!(entries[1].display_order, Some(42));
                assert_eq!(entries[1].disabled, Some(true));
                assert_eq!(entries[1].selective_logic, Some(SelectiveLogic::NotAny));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let set_lb: TavernHelperRequest = serde_json::from_value(json!({
            "action": "set_lorebook_entries",
            "book": "Chronicle",
            "entries": [{ "uid": 1, "content": "Updated", "enabled": false }]
        }))
        .expect("set_lorebook_entries partial patch");
        match set_lb {
            TavernHelperRequest::SetLorebookEntries { entries, .. } => {
                assert_eq!(entries[0].uid, Some(1));
                assert_eq!(entries[0].enabled, Some(false));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        // Smoke-check all remaining action variants deserialize cleanly.
        let remaining = vec![
            json!({ "action": "replace_variables", "context": {}, "variables": { "a": 1 }, "option": {} }),
            json!({ "action": "insert_or_assign_variables", "context": {}, "variables": { "a": 2 }, "option": {} }),
            json!({ "action": "delete_variable", "context": {}, "path": "a", "option": {} }),
            json!({ "action": "get_lorebook_names" }),
            json!({ "action": "get_lorebook_entries", "book": "Chronicle", "filter": { "comment_contains": "v", "enabled_only": true } }),
            json!({ "action": "delete_lorebook_entries", "book": "Chronicle", "uids": [1] }),
            json!({ "action": "get_chat_messages", "context": {}, "range": "0-1", "options": { "include_swipes": true, "hide_state": "all" } }),
            json!({ "action": "delete_chat_messages", "context": {}, "ids": [0] }),
            json!({ "action": "get_last_message_id", "context": {} }),
            json!({ "action": "get_tavern_regexes", "context": {}, "query": { "enable_state": "enabled" } }),
            json!({ "action": "replace_tavern_regexes", "context": {}, "scope": "global", "regexes": [] }),
            json!({ "action": "format_as_tavern_regexed_string", "context": {}, "request": { "text": "x", "placement": 2, "is_markdown": true, "is_prompt": false, "is_edit": false } }),
            json!({ "action": "stop_all_generation" }),
            json!({ "action": "get_context_snapshot", "context": {} }),
            json!({ "action": "substitute_params", "context": {}, "text": "{{char}}" }),
            json!({ "action": "trigger_slash", "context": {}, "command": "/pass ok", "locale": "en-US" }),
            json!({ "action": "approve_script", "scope": "character", "ownerId": "Hero", "id": "s1", "expectedSha256": "deadbeef" }),
            json!({ "action": "approve_script", "scope": "global", "id": "s2", "expectedSha256": "deadbeef", "locale": "zh-CN" }),
        ];
        for payload in remaining {
            serde_json::from_value::<TavernHelperRequest>(payload.clone())
                .unwrap_or_else(|e| panic!("failed to deserialize {payload}: {e}"));
        }
    }
}
