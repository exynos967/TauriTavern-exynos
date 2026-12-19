use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tauri::{State, WebviewWindow};
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernChatMessagePatchDto, TavernChatMessagesOptionsDto,
    TavernCreateChatMessageDto, TavernFormatRegexRequestDto, TavernGenerateConfigDto,
    TavernGenerateRawConfigDto, TavernLorebookEntryFilterDto, TavernLorebookEntryInputDto,
    TavernRegexQueryDto, TavernVariableOptionDto,
};
use tt_domain::models::regex_script::{RegexScript, RegexScriptScope};

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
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
        ];
        for payload in remaining {
            serde_json::from_value::<TavernHelperRequest>(payload.clone())
                .unwrap_or_else(|e| panic!("failed to deserialize {payload}: {e}"));
        }
    }
}
