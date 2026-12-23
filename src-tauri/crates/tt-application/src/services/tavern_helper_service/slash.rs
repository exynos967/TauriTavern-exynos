use serde_json::{Map, Value};
use tt_contracts::prompt_template::CommittedScopeUpdateDto;
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernChatMessagePatchDto, TavernCreateChatMessageDto,
    TavernGenerateConfigDto, TavernGenerateRawConfigDto, TavernSlashExecuteResultDto,
    TavernVariableOptionDto, TavernVariableScopeDto, TavernVariablesResultDto,
};
use tt_domain::models::settings::revision::{SettingsRevisionTransition, try_set_dot_path_value};
use tt_domain::models::world_info::WorldEntry;
use tt_domain::slash_command::{SlashCommandKind, parse_slash_pipeline, substitute_pipe};

use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use crate::errors::ApplicationError;
use crate::services::prompt_template_service::get_path_value;

use super::messages::parse_message_range;
use super::{TavernHelperService, require_chat_ref};

impl TavernHelperService {
    // =========================================================================
    // 7. High-Frequency `triggerSlash(command)` Unified Rust Executor
    // =========================================================================

    pub async fn trigger_slash(
        &self,
        ctx: &TavernChatContextDto,
        command: &str,
    ) -> Result<TavernSlashExecuteResultDto, ApplicationError> {
        self.trigger_slash_with_authorizer(ctx, command, |_| async { Ok(()) })
            .await
    }

    /// Executes a high-frequency TavernHelper slash command pipeline while authorizing the
    /// EXACT prepared generation DTO for any `/gen` or `/genraw` stage BEFORE committing
    /// compiled variable side effects or executing the provider call (P1-R4-11).
    pub async fn trigger_slash_with_authorizer<F, Fut>(
        &self,
        ctx: &TavernChatContextDto,
        command: &str,
        mut authorize_generate: F,
    ) -> Result<TavernSlashExecuteResultDto, ApplicationError>
    where
        F: FnMut(ChatCompletionGenerateRequestDto) -> Fut,
        Fut: std::future::Future<Output = Result<(), ApplicationError>>,
    {
        // Fail-fast parsing: any unsupported command or closure returns DomainError::Unsupported.
        let pipeline = parse_slash_pipeline(command)?;
        let mut pipe = String::new();
        let mut echoes = Vec::new();
        let mut mutated_chat = false;
        let mut mutated_variables = false;
        let mut mutated_world_info = false;
        let mut trigger_requested = false;
        let mut generated_text: Option<String> = None;
        let mut chat_variables: Option<Map<String, Value>> = None;
        let mut global_variables: Option<Map<String, Value>> = None;
        let mut committed_scopes: Vec<CommittedScopeUpdateDto> = Vec::new();
        let mut settings_revision_transitions: Vec<SettingsRevisionTransition> = Vec::new();
        let mut latest_chat_revision: Option<i64> = None;
        let record_chat_revision = |slot: &mut Option<i64>, rev: Option<i64>| {
            if let Some(next) = rev {
                *slot = Some(slot.map_or(next, |prev| prev.max(next)));
            }
        };
        let push_scope_update = |list: &mut Vec<CommittedScopeUpdateDto>,
                                 res: &TavernVariablesResultDto| {
            let scope_str = match res.scope {
                TavernVariableScopeDto::Global => "global",
                TavernVariableScopeDto::Preset => "preset",
                TavernVariableScopeDto::Character => "character",
                TavernVariableScopeDto::Chat => "chat",
                TavernVariableScopeDto::Message => "message",
                TavernVariableScopeDto::Script => "script",
                TavernVariableScopeDto::Extension => "extension",
            };
            list.retain(|existing| existing.scope_key != res.scope_key);
            list.push(CommittedScopeUpdateDto {
                scope: scope_str.to_string(),
                scope_key: res.scope_key.clone(),
                revision: res.revision,
                variables: res.variables.clone(),
                resolved_message_id: res.resolved_message_id,
                resolved_swipe_id: res.resolved_swipe_id,
            });
        };

        let stage_result: Result<(), ApplicationError> = async {
            for stage in pipeline.stages {
                let arg = substitute_pipe(&stage.unnamed_arg, &pipe);
                let named = |k: &str| stage.named_args.get(k).map(|v| substitute_pipe(v, &pipe));

                match stage.kind {
                    SlashCommandKind::Pass => {
                        pipe = arg;
                    }
                    SlashCommandKind::Return => {
                        pipe = arg;
                        break;
                    }
                    SlashCommandKind::Echo => {
                        echoes.push(arg.clone());
                        pipe = arg;
                    }
                    SlashCommandKind::Send => {
                        let created = self
                            .create_chat_messages(
                                ctx,
                                vec![TavernCreateChatMessageDto {
                                    role: "user".to_string(),
                                    name: named("name"),
                                    message: arg.clone(),
                                    is_hidden: false,
                                    insert_at: named("at").and_then(|s| s.parse::<usize>().ok()),
                                    extra: None,
                                }],
                            )
                            .await?;
                        mutated_chat = true;
                        pipe = created
                            .first()
                            .map(|m| m.message_id.to_string())
                            .unwrap_or_default();
                    }
                    SlashCommandKind::SendAs => {
                        let created = self
                            .create_chat_messages(
                                ctx,
                                vec![TavernCreateChatMessageDto {
                                    role: "assistant".to_string(),
                                    name: named("name"),
                                    message: arg.clone(),
                                    is_hidden: false,
                                    insert_at: named("at").and_then(|s| s.parse::<usize>().ok()),
                                    extra: None,
                                }],
                            )
                            .await?;
                        mutated_chat = true;
                        pipe = created
                            .first()
                            .map(|m| m.message_id.to_string())
                            .unwrap_or_default();
                    }
                    SlashCommandKind::Sys => {
                        let created = self
                            .create_chat_messages(
                                ctx,
                                vec![TavernCreateChatMessageDto {
                                    role: "system".to_string(),
                                    name: named("name"),
                                    message: arg.clone(),
                                    is_hidden: false,
                                    insert_at: named("at").and_then(|s| s.parse::<usize>().ok()),
                                    extra: None,
                                }],
                            )
                            .await?;
                        mutated_chat = true;
                        pipe = created
                            .first()
                            .map(|m| m.message_id.to_string())
                            .unwrap_or_default();
                    }
                    SlashCommandKind::Hide | SlashCommandKind::Unhide => {
                        let hide = stage.kind == SlashCommandKind::Hide;
                        let range = if arg.trim().is_empty() {
                            "last"
                        } else {
                            arg.trim()
                        };
                        let (_h, msgs) = self.load_raw_chat_records(ctx).await?;
                        let indices = parse_message_range(range, msgs.len())?;
                        let patches = indices
                            .into_iter()
                            .map(|id| TavernChatMessagePatchDto {
                                message_id: id,
                                message: None,
                                name: None,
                                role: None,
                                is_hidden: Some(hide),
                                swipe_id: None,
                                swipes: None,
                                extra: None,
                            })
                            .collect();
                        let _ = self.set_chat_messages(ctx, patches).await?;
                        mutated_chat = true;
                        pipe = String::new();
                    }
                    SlashCommandKind::Del => {
                        let (_h, msgs) = self.load_raw_chat_records(ctx).await?;
                        let count = arg.trim().parse::<usize>().unwrap_or(1);
                        let start = msgs.len().saturating_sub(count);
                        let ids: Vec<usize> = (start..msgs.len()).collect();
                        let removed = self.delete_chat_messages(ctx, ids).await?;
                        mutated_chat |= removed > 0;
                        pipe = removed.to_string();
                    }
                    SlashCommandKind::Trigger => {
                        trigger_requested = true;
                        pipe = arg;
                    }
                    SlashCommandKind::Abort => {
                        let res = self.stop_all_generation().await?;
                        pipe = res.stopped_ids.join(",");
                    }
                    SlashCommandKind::Gen => {
                        let prepared = self
                            .prepare_generate(
                                ctx,
                                TavernGenerateConfigDto {
                                    user_input: (!arg.trim().is_empty()).then_some(arg),
                                    should_stream: false,
                                    ..Default::default()
                                },
                            )
                            .await?;
                        authorize_generate(prepared.request_dto.clone()).await?;
                        let res = self
                            .commit_and_execute_prepared_generation_with_notify(
                                prepared,
                                !mutated_chat,
                            )
                            .await?;
                        if !res.committed_scopes.is_empty() {
                            mutated_variables = true;
                            for sc in res.committed_scopes {
                                committed_scopes
                                    .retain(|existing| existing.scope_key != sc.scope_key);
                                committed_scopes.push(sc);
                            }
                        }
                        if let Some(tr) = res.settings_revision_transition {
                            settings_revision_transitions.push(tr);
                        }
                        record_chat_revision(&mut latest_chat_revision, res.chat_revision);
                        let text = res.text.unwrap_or_default();
                        generated_text = Some(text.clone());
                        pipe = text;
                    }
                    SlashCommandKind::GenRaw => {
                        let (gen_id, should_stream, dto) = self
                            .prepare_generate_raw(
                                ctx,
                                TavernGenerateRawConfigDto {
                                    user_input: (!arg.trim().is_empty()).then_some(arg),
                                    should_stream: false,
                                    ..Default::default()
                                },
                            )
                            .await?;
                        authorize_generate(dto.clone()).await?;
                        let res = self
                            .execute_prepared_generation(gen_id, should_stream, dto)
                            .await?;
                        let text = res.text.unwrap_or_default();
                        generated_text = Some(text.clone());
                        pipe = text;
                    }
                    SlashCommandKind::SetVar | SlashCommandKind::SetGlobalVar => {
                        let scope = if stage.kind == SlashCommandKind::SetGlobalVar {
                            TavernVariableScopeDto::Global
                        } else {
                            TavernVariableScopeDto::Chat
                        };
                        let key = named("key").ok_or_else(|| {
                            ApplicationError::ValidationError(format!(
                                "/{} requires key=<name>",
                                stage.raw_name
                            ))
                        })?;
                        let val = parse_slash_scalar_or_json(&arg);
                        let res = self
                            .mutate_variables(
                                ctx,
                                &TavernVariableOptionDto {
                                    scope,
                                    ..Default::default()
                                },
                                move |mut vars| {
                                    try_set_dot_path_value(&mut vars, &key, val)?;
                                    Ok((vars, None))
                                },
                            )
                            .await?;
                        mutated_variables = true;
                        push_scope_update(&mut committed_scopes, &res);
                        record_chat_revision(&mut latest_chat_revision, res.chat_revision);
                        if let Some(tr) = res.settings_revision_transition {
                            settings_revision_transitions.push(tr);
                        }
                        match scope {
                            TavernVariableScopeDto::Chat => chat_variables = Some(res.variables),
                            TavernVariableScopeDto::Global => {
                                global_variables = Some(res.variables)
                            }
                            _ => {}
                        }
                        pipe = arg;
                    }
                    SlashCommandKind::GetVar | SlashCommandKind::GetGlobalVar => {
                        let scope = if stage.kind == SlashCommandKind::GetGlobalVar {
                            TavernVariableScopeDto::Global
                        } else {
                            TavernVariableScopeDto::Chat
                        };
                        let key = named("key")
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| arg.trim().to_string());
                        let res = self
                            .get_variables(
                                ctx,
                                &TavernVariableOptionDto {
                                    scope,
                                    ..Default::default()
                                },
                            )
                            .await?;
                        pipe = get_path_value(&res.variables, &key)
                            .map(json_to_slash_string)
                            .unwrap_or_default();
                    }
                    SlashCommandKind::AddVar => {
                        let key = named("key").ok_or_else(|| {
                            ApplicationError::ValidationError(
                                "/addvar requires key=<name>".to_string(),
                            )
                        })?;
                        let delta = parse_slash_scalar_or_json(&arg);
                        let key_for_write = key.clone();
                        let res = self
                            .mutate_variables(
                                ctx,
                                &TavernVariableOptionDto {
                                    scope: TavernVariableScopeDto::Chat,
                                    ..Default::default()
                                },
                                move |mut vars| {
                                    let cur = get_path_value(&vars, &key_for_write).cloned();
                                    let next = add_json_values(cur, delta);
                                    try_set_dot_path_value(&mut vars, &key_for_write, next)?;
                                    Ok((vars, None))
                                },
                            )
                            .await?;
                        mutated_variables = true;
                        push_scope_update(&mut committed_scopes, &res);
                        record_chat_revision(&mut latest_chat_revision, res.chat_revision);
                        pipe = get_path_value(&res.variables, &key)
                            .map(json_to_slash_string)
                            .unwrap_or_default();
                        chat_variables = Some(res.variables);
                    }
                    SlashCommandKind::IncVar | SlashCommandKind::DecVar => {
                        let key = named("key")
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| arg.trim().to_string());
                        let step = if stage.kind == SlashCommandKind::IncVar {
                            1.0
                        } else {
                            -1.0
                        };
                        let key_for_write = key.clone();
                        let res = self
                            .mutate_variables(
                                ctx,
                                &TavernVariableOptionDto {
                                    scope: TavernVariableScopeDto::Chat,
                                    ..Default::default()
                                },
                                move |mut vars| {
                                    let cur = get_path_value(&vars, &key_for_write)
                                        .and_then(json_as_f64)
                                        .unwrap_or(0.0);
                                    let next_num = cur + step;
                                    let next_val = if next_num.fract() == 0.0 {
                                        Value::from(next_num as i64)
                                    } else {
                                        Value::from(next_num)
                                    };
                                    try_set_dot_path_value(&mut vars, &key_for_write, next_val)?;
                                    Ok((vars, None))
                                },
                            )
                            .await?;
                        mutated_variables = true;
                        push_scope_update(&mut committed_scopes, &res);
                        record_chat_revision(&mut latest_chat_revision, res.chat_revision);
                        pipe = get_path_value(&res.variables, &key)
                            .map(json_to_slash_string)
                            .unwrap_or_default();
                        chat_variables = Some(res.variables);
                    }
                    SlashCommandKind::FlushVar => {
                        let key = named("key")
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| arg.trim().to_string());
                        let res = self
                            .delete_variable(
                                ctx,
                                &key,
                                &TavernVariableOptionDto {
                                    scope: TavernVariableScopeDto::Chat,
                                    ..Default::default()
                                },
                            )
                            .await?;
                        mutated_variables = true;
                        push_scope_update(&mut committed_scopes, &res);
                        record_chat_revision(&mut latest_chat_revision, res.chat_revision);
                        chat_variables = Some(res.variables);
                        pipe = String::new();
                    }
                    SlashCommandKind::GetWi => {
                        let book = named("file").or_else(|| named("book")).ok_or_else(|| {
                            ApplicationError::ValidationError(
                                "/getwi requires file=<lorebook>".to_string(),
                            )
                        })?;
                        let field = named("field").unwrap_or_else(|| "content".to_string());
                        let entries = self.world_info_engine.list_entries(&book).await?;
                        let uid_target = arg.trim().parse::<i64>().ok();
                        let found = entries.into_iter().find(|e| {
                            uid_target.is_some_and(|u| e.uid == u)
                                || e.comment.eq_ignore_ascii_case(arg.trim())
                                || e.keys.iter().any(|k| k.eq_ignore_ascii_case(arg.trim()))
                        });
                        pipe = found
                            .map(|e| read_world_entry_field(&e, &field))
                            .unwrap_or_default();
                    }
                    SlashCommandKind::SetWi => {
                        let book = named("file").or_else(|| named("book")).ok_or_else(|| {
                            ApplicationError::ValidationError(
                                "/setwi requires file=<lorebook>".to_string(),
                            )
                        })?;
                        let uid = named("uid")
                            .and_then(|s| s.parse::<i64>().ok())
                            .ok_or_else(|| {
                                ApplicationError::ValidationError(
                                    "/setwi requires uid=<number>".to_string(),
                                )
                            })?;
                        let field = named("field").unwrap_or_else(|| "content".to_string());
                        let mut entry = self
                            .world_info_engine
                            .get_entry(&book, uid)
                            .await?
                            .ok_or_else(|| {
                                ApplicationError::NotFound(format!(
                                    "WorldInfo entry `{book}#{uid}` not found"
                                ))
                            })?;
                        apply_world_entry_field(&mut entry, &field, &arg)?;
                        self.world_info_engine.upsert_entry(&book, entry).await?;
                        mutated_world_info = true;
                        pipe = arg;
                    }
                    SlashCommandKind::FindEntry => {
                        let book = named("file").or_else(|| named("book")).ok_or_else(|| {
                            ApplicationError::ValidationError(
                                "/findentry requires file=<lorebook>".to_string(),
                            )
                        })?;
                        let field = named("field").unwrap_or_else(|| "key".to_string());
                        let needle = arg.trim().to_ascii_lowercase();
                        let entries = self.world_info_engine.list_entries(&book).await?;
                        let found = entries.into_iter().find(|e| match field.as_str() {
                            "comment" => e.comment.to_ascii_lowercase().contains(&needle),
                            "content" => e.content.to_ascii_lowercase().contains(&needle),
                            _ => e
                                .keys
                                .iter()
                                .any(|k| k.to_ascii_lowercase().contains(&needle)),
                        });
                        pipe = found.map(|e| e.uid.to_string()).unwrap_or_default();
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(err) = stage_result {
            if !mutated_chat
                && let Some(rev) = latest_chat_revision
                && let Ok(chat_ref) = require_chat_ref(ctx)
            {
                self.host_scope_coordinator
                    .notify_chat_projection_revision(&chat_ref, rev);
            }
            return Err(err);
        }

        // Compose contiguous settings revision transitions (`A->B`, `B->C` => `A->C`) AND
        // return the full ordered chain `settings_revision_transitions` so callers always
        // converge without missing intermediate links (P1-R4-08).
        let settings_revision_transition = if settings_revision_transitions.is_empty() {
            None
        } else {
            let contiguous = settings_revision_transitions
                .windows(2)
                .all(|pair| pair[0].current == pair[1].previous);
            if contiguous {
                Some(SettingsRevisionTransition {
                    previous: settings_revision_transitions
                        .first()
                        .unwrap()
                        .previous
                        .clone(),
                    current: settings_revision_transitions
                        .last()
                        .unwrap()
                        .current
                        .clone(),
                })
            } else {
                settings_revision_transitions.last().cloned()
            }
        };

        Ok(TavernSlashExecuteResultDto {
            pipe,
            echoes,
            mutated_chat,
            mutated_variables,
            mutated_world_info,
            trigger_requested,
            generated_text,
            chat_variables,
            global_variables,
            committed_scopes,
            settings_revision_transition,
            settings_revision_transitions,
            chat_revision: (!mutated_chat).then_some(latest_chat_revision).flatten(),
        })
    }
}

fn parse_slash_scalar_or_json(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Value::String(String::new());
    }
    if trimmed == "true" {
        return Value::Bool(true);
    }
    if trimmed == "false" {
        return Value::Bool(false);
    }
    if trimmed == "null" {
        return Value::Null;
    }
    if let Ok(int_val) = trimmed.parse::<i64>() {
        return Value::from(int_val);
    }
    if let Ok(float_val) = trimmed.parse::<f64>()
        && float_val.is_finite()
    {
        return Value::from(float_val);
    }
    if ((trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']')))
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
    {
        return parsed;
    }
    Value::String(raw.to_string())
}

fn json_to_slash_string(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn json_as_f64(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn add_json_values(current: Option<Value>, delta: Value) -> Value {
    match (current, delta) {
        (None, d) | (Some(Value::Null), d) => d,
        (Some(Value::Array(mut arr)), d) => {
            arr.push(d);
            Value::Array(arr)
        }
        (Some(cur), d) => {
            if let (Some(a), Some(b)) = (json_as_f64(&cur), json_as_f64(&d)) {
                let sum = a + b;
                if sum.fract() == 0.0 {
                    Value::from(sum as i64)
                } else {
                    Value::from(sum)
                }
            } else {
                Value::String(format!(
                    "{}{}",
                    json_to_slash_string(&cur),
                    json_to_slash_string(&d)
                ))
            }
        }
    }
}

fn read_world_entry_field(entry: &WorldEntry, field: &str) -> String {
    match field.to_ascii_lowercase().as_str() {
        "content" => entry.content.clone(),
        "comment" => entry.comment.clone(),
        "key" | "keys" => entry.keys.join(", "),
        "keysecondary" => entry.secondary_keys.join(", "),
        "disable" | "disabled" => entry.disabled.to_string(),
        "constant" => entry.constant.to_string(),
        "order" => entry.display_order.to_string(),
        "depth" => entry.depth.to_string(),
        "uid" => entry.uid.to_string(),
        _ => entry.content.clone(),
    }
}

fn apply_world_entry_field(
    entry: &mut WorldEntry,
    field: &str,
    value: &str,
) -> Result<(), ApplicationError> {
    match field.to_ascii_lowercase().as_str() {
        "content" => entry.content = value.to_string(),
        "comment" => entry.comment = value.to_string(),
        "key" | "keys" => {
            entry.keys = value
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
        "keysecondary" => {
            entry.secondary_keys = value
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
        "disable" | "disabled" => {
            entry.disabled = matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1");
        }
        "constant" => {
            entry.constant = matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1");
        }
        "order" => {
            entry.display_order = value.trim().parse::<i64>().map_err(|_| {
                ApplicationError::ValidationError(format!("Invalid order value `{value}`"))
            })?;
        }
        "depth" => {
            entry.depth = value.trim().parse::<i32>().map_err(|_| {
                ApplicationError::ValidationError(format!("Invalid depth value `{value}`"))
            })?;
        }
        other => {
            return Err(ApplicationError::ValidationError(format!(
                "Unsupported /setwi field `{other}`"
            )));
        }
    }
    Ok(())
}
