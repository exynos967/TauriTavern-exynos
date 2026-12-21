//! The host the replay runs in: Tauri's mock runtime, the repository's own bundled resources, and no page, peer,
//! archive or background worker.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tauri::test::{MockRuntime, mock_builder, mock_context, noop_assets};
use tauri::{App, Manager, State, WebviewWindow, WebviewWindowBuilder};

use crate::app::{AppState, HostEnvironment, SafeMode, StartupProfile};
use crate::infrastructure::agent_extension_tools::AgentExtensionTools;
use crate::infrastructure::assets::{
    BundledResources, map_resource_error, normalize_resource_relative_path,
};
use crate::infrastructure::logging::llm_api_logs::LlmApiLogStore;
use crate::infrastructure::paths::{RuntimeMode, RuntimePaths};
use crate::presentation::commands as c;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::commands::tavern_helper_commands::TavernHelperRequest;
use crate::presentation::errors::CommandError;
use tt_adapter_http::HttpClientPool;
use tt_adapter_storage_core::commit_stage::PageGeneration;
use tt_application::errors::ApplicationError;
use tt_contracts::lan_discovery::LanDiscoveredDevice;
use tt_contracts::sync::SyncJobEvent;
use tt_contracts::sync_automation::{SyncAutomationStatus, SyncAutomationToastEvent};
use tt_contracts::vector::LocalModelDownloadEvent;
use tt_domain::errors::DomainError;
use tt_domain::models::script::ScriptKey;
use tt_ports::data_archive::{
    DataArchiveFileGateway, ExportArchiveExecutionRequest, ImportArchiveExecutionRequest,
    UserBackupArchiveTarget,
};
use tt_ports::lan_sync::{LanPairingApprovalRequest, PairingApproval};
use tt_ports::repositories::vector_repository::LocalModelDownloadEventPublisher;
use tt_ports::sync::SyncHostEvents;

/// `MockRuntime`-compatible replay wrapper for `tavern_helper_handle` (the production command
/// takes `tauri::WebviewWindow<Wry>` only for network generation consent prompts, which the perf
/// replay skips).
#[tauri::command]
async fn tavern_helper_handle(
    request: TavernHelperRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.runtime.tavern_helper_service;
    let scripts = &app_state.services.library.script_service;
    fn to_val<T: serde::Serialize>(v: T) -> Result<Value, CommandError> {
        serde_json::to_value(v).map_err(|e| CommandError::InternalServerError(e.to_string()))
    }

    match request {
        TavernHelperRequest::GetVariables {
            mut context,
            option,
        } => {
            log_command("perf:tavern_helper_handle get_variables");
            let snapshot = match service.get_variables(&context, &option).await {
                Ok(snap) => snap,
                Err(ApplicationError::NotFound(_)) if context.message_id.is_some() => {
                    // During streaming, optimistic assistant placeholders reference `len` before
                    // `commit_native_generation_message` persists that floor to SQLite.
                    context.message_id = None;
                    context.swipe_id = None;
                    service
                        .get_variables(&context, &option)
                        .await
                        .map_err(map_command_error("Failed to read TavernHelper variables"))?
                }
                Err(err) => {
                    return Err(map_command_error("Failed to read TavernHelper variables")(
                        err,
                    ));
                }
            };
            to_val(snapshot)
        }
        TavernHelperRequest::ReplaceVariables {
            context,
            variables,
            option,
        } => {
            log_command("perf:tavern_helper_handle replace_variables");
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
            log_command("perf:tavern_helper_handle insert_or_assign_variables");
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
            log_command("perf:tavern_helper_handle insert_variables");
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
            log_command("perf:tavern_helper_handle delete_variable");
            to_val(
                service
                    .delete_variable(&context, &path, &option)
                    .await
                    .map_err(map_command_error("Failed to delete TavernHelper variable"))?,
            )
        }
        TavernHelperRequest::GetLorebookNames => {
            log_command("perf:tavern_helper_handle get_lorebook_names");
            to_val(
                service
                    .get_lorebook_names()
                    .await
                    .map_err(map_command_error("Failed to list lorebook names"))?,
            )
        }
        TavernHelperRequest::GetLorebookEntries { book, filter } => {
            log_command("perf:tavern_helper_handle get_lorebook_entries");
            to_val(
                service
                    .get_lorebook_entries(&book, filter.as_ref())
                    .await
                    .map_err(map_command_error("Failed to read lorebook entries"))?,
            )
        }
        TavernHelperRequest::SetLorebookEntries { book, entries } => {
            log_command("perf:tavern_helper_handle set_lorebook_entries");
            to_val(
                service
                    .set_lorebook_entries(&book, entries)
                    .await
                    .map_err(map_command_error("Failed to update lorebook entries"))?,
            )
        }
        TavernHelperRequest::CreateLorebookEntries { book, entries } => {
            log_command("perf:tavern_helper_handle create_lorebook_entries");
            to_val(
                service
                    .create_lorebook_entries(&book, entries)
                    .await
                    .map_err(map_command_error("Failed to create lorebook entries"))?,
            )
        }
        TavernHelperRequest::DeleteLorebookEntries { book, uids } => {
            log_command("perf:tavern_helper_handle delete_lorebook_entries");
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
            log_command("perf:tavern_helper_handle get_chat_messages");
            to_val(
                service
                    .get_chat_messages(&context, &range, &options)
                    .await
                    .map_err(map_command_error("Failed to read chat messages"))?,
            )
        }
        TavernHelperRequest::SetChatMessages { context, messages } => {
            log_command("perf:tavern_helper_handle set_chat_messages");
            to_val(
                service
                    .set_chat_messages(&context, messages)
                    .await
                    .map_err(map_command_error("Failed to update chat messages"))?,
            )
        }
        TavernHelperRequest::CreateChatMessages { context, messages } => {
            log_command("perf:tavern_helper_handle create_chat_messages");
            to_val(
                service
                    .create_chat_messages(&context, messages)
                    .await
                    .map_err(map_command_error("Failed to create chat messages"))?,
            )
        }
        TavernHelperRequest::DeleteChatMessages { context, ids } => {
            log_command("perf:tavern_helper_handle delete_chat_messages");
            let deleted = service
                .delete_chat_messages(&context, ids)
                .await
                .map_err(map_command_error("Failed to delete chat messages"))?;
            Ok(json!({ "deleted": deleted }))
        }
        TavernHelperRequest::GetLastMessageId { context } => {
            log_command("perf:tavern_helper_handle get_last_message_id");
            let id = service
                .get_last_message_id(&context)
                .await
                .map_err(map_command_error("Failed to get last message id"))?;
            Ok(json!({ "lastMessageId": id }))
        }
        TavernHelperRequest::GetTavernRegexes { context, query } => {
            log_command("perf:tavern_helper_handle get_tavern_regexes");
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
            log_command("perf:tavern_helper_handle replace_tavern_regexes");
            to_val(
                service
                    .replace_tavern_regexes(&context, scope, regexes)
                    .await
                    .map_err(map_command_error("Failed to replace TavernHelper regexes"))?,
            )
        }
        TavernHelperRequest::FormatAsTavernRegexedString { context, request } => {
            log_command("perf:tavern_helper_handle format_as_tavern_regexed_string");
            let formatted = service
                .format_as_tavern_regexed_string(&context, &request)
                .await
                .map_err(map_command_error("Failed to apply TavernHelper regexes"))?;
            Ok(json!({ "text": formatted }))
        }
        TavernHelperRequest::StopGenerationById { generation_id } => {
            log_command("perf:tavern_helper_handle stop_generation_by_id");
            to_val(
                service
                    .stop_generation_by_id(&generation_id)
                    .await
                    .map_err(map_command_error("Failed to stop TavernHelper generation"))?,
            )
        }
        TavernHelperRequest::StopAllGeneration => {
            log_command("perf:tavern_helper_handle stop_all_generation");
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
            log_command("perf:tavern_helper_handle get_context_snapshot");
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
            log_command("perf:tavern_helper_handle substitute_params");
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
            context, command, ..
        } => {
            log_command("perf:tavern_helper_handle trigger_slash");
            to_val(
                service
                    .trigger_slash_with_authorizer(&context, &command, |_dto| async { Ok(()) })
                    .await
                    .map_err(map_command_error("Failed to execute slash command"))?,
            )
        }
        TavernHelperRequest::ListActiveScripts { context } => {
            log_command("perf:tavern_helper_handle list_active_scripts");
            let char_ref = context
                .character_id
                .as_deref()
                .or(context.character_name.as_deref());
            to_val(
                scripts
                    .list_active_scripts(context.preset_name.as_deref(), char_ref)
                    .await
                    .map_err(map_command_error(
                        "Failed to list active TavernHelper scripts",
                    ))?,
            )
        }
        TavernHelperRequest::ListScopeScripts { scope, owner_id } => {
            log_command("perf:tavern_helper_handle list_scope_scripts");
            to_val(scripts.list_scope_scripts(scope, &owner_id).await.map_err(
                map_command_error("Failed to list scoped TavernHelper scripts"),
            )?)
        }
        TavernHelperRequest::ApproveScript {
            scope,
            owner_id,
            id,
            expected_sha256,
        } => {
            log_command("perf:tavern_helper_handle approve_script");
            let key = ScriptKey::new(scope, owner_id, id)
                .map_err(map_command_error("Invalid script key for approve"))?;
            to_val(
                scripts
                    .approve_script(&key, &expected_sha256)
                    .await
                    .map_err(map_command_error("Failed to approve TavernHelper script"))?,
            )
        }
        TavernHelperRequest::RevokeScriptApproval {
            scope,
            owner_id,
            id,
        } => {
            log_command("perf:tavern_helper_handle revoke_script_approval");
            let key = ScriptKey::new(scope, owner_id, id)
                .map_err(map_command_error("Invalid script key for revoke"))?;
            to_val(
                scripts
                    .revoke_script_approval(&key)
                    .await
                    .map_err(map_command_error(
                        "Failed to revoke TavernHelper script approval",
                    ))?,
            )
        }
        other => Err(CommandError::InternalServerError(format!(
            "Unsupported tavern_helper_handle variant in perf replay: {other:?}"
        ))),
    }
}

/// `repo` is the checkout whose bundled resources the app ships.
pub(super) fn mock_app(
    repo: &Path,
) -> Result<(App<MockRuntime>, WebviewWindow<MockRuntime>), String> {
    let resources = Arc::new(RepositoryResources::load(repo)?);
    let app = mock_builder()
        .manage(resources)
        .invoke_handler(tauri::generate_handler![
            c::settings_commands::get_tauritavern_settings,
            c::safe_mode_commands::get_safe_mode_prompt,
            c::bridge::get_client_version,
            c::bootstrap_commands::get_bootstrap_metadata,
            c::settings_commands::get_sillytavern_settings,
            c::background_commands::get_all_backgrounds,
            c::image_metadata_commands::image_metadata_handle,
            c::background_commands::get_all_background_metadata,
            c::extension_store_commands::open_extension_store_entry,
            c::byte_reader_commands::read_bytes,
            c::extension_store_commands::begin_extension_store_commit,
            c::extension_store_commands::append_extension_store_commit_chunk,
            c::extension_store_commands::finish_extension_store_commit,
            c::agent_commands::agent_profile_handle,
            c::skill_commands::list_skills,
            c::mcp_commands::mcp_handle,
            c::llm_connection_commands::llm_connection_handle,
            c::sync_commands::sync_handle,
            c::character_commands::get_all_characters,
            c::character_commands::get_character_chats_by_id,
            c::character_commands::get_character,
            c::chat_commands::list_chat_summaries,
            c::chat_commands::list_recent_chat_summaries,
            c::chat_commands::search_chats,
            c::chat_commands::open_chat_payload_jsonl,
            c::native_shell::chat_window::read_chat_tail_window,
            c::native_shell::chat_lifecycle::create_character_chat,
            c::native_shell::chat_lifecycle::fork_character_chat_branch,
            c::native_shell::generation_commit::commit_native_generation_message,
            c::chat_state_commands::chat_state_handle,
            tavern_helper_handle,
            c::agent_commands::agent_run_handle,
            c::agent_session_commands::agent_session_handle,
            c::world_info_commands::list_world_info,
            c::world_info_commands::get_world_info,
            c::world_info_commands::world_info_engine_handle,
            c::preset_commands::save_preset,
            c::preset_commands::delete_preset,
            c::preset_commands::restore_preset,
            c::prompt_template_commands::prompt_template_handle,
            c::chat_completion_commands::compile_chat_context_preview,
            c::chat_completion_commands::compile_chat_context,
            c::generation_commands::read_generation_stream,
            c::generation_commands::close_generation_stream,
            c::generation_commands::cancel_generation,
            c::tokenizer_commands::count_openai_tokens_batch,
            c::avatar_commands::get_personas,
            c::quick_reply_commands::save_quick_reply_set,
            c::settings_commands::begin_settings_commit,
            c::settings_commands::append_settings_commit_chunk,
            c::settings_commands::finish_settings_commit,
            c::secret_commands::secret_handle,
            c::chat_commands::chat_history_generation_started,
            c::chat_commit_commands::begin_chat_commit,
            c::chat_commit_commands::append_chat_commit_chunk,
            c::chat_commit_commands::finish_chat_commit,
            c::chat_commands::chat_history_generation_finished,
            c::world_info_commands::begin_world_info_commit,
            c::world_info_commands::append_world_info_commit_chunk,
            c::world_info_commands::finish_world_info_commit,
        ])
        .build(mock_context(noop_assets()))
        .map_err(|error| error.to_string())?;
    let window = WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .map_err(|error| error.to_string())?;
    Ok((app, window))
}

/// Starts the backend as the app's launch does. `root` holds the data root at `root/data`.
pub(super) async fn start_backend(app: &App<MockRuntime>, root: &Path) -> Result<(), String> {
    let runtime_paths = RuntimePaths::new(RuntimeMode::Standard, root.to_path_buf());
    app.manage(Arc::new(SafeMode::register_launch(&runtime_paths.app_root)));
    let (startup_profile, sqlite_library) =
        StartupProfile::load_with_progress(&runtime_paths.data_root, &|_| {})
            .map_err(|error| error.to_string())?;
    let environment = HostEnvironment {
        http_client_pool: Arc::new(HttpClientPool::new(crate::product::USER_AGENT)),
        page_generation: Arc::new(PageGeneration::default()),
        llm_api_log_store: Arc::new(LlmApiLogStore::new(
            app.handle().clone(),
            runtime_paths.log_root.clone(),
        )),
        agent_extension_tools: Arc::new(AgentExtensionTools::default()),
        bundled_resources: app.state::<Arc<RepositoryResources>>().inner().clone(),
        generation_background_runtime: None,
        data_archive_file_gateway: Arc::new(Detached),
        sync_host_events: Arc::new(Detached),
        pairing_approval: Arc::new(Detached),
        local_model_download_events: Arc::new(Detached),
        startup_status: Arc::new(|_| {}),
    };
    let state = AppState::new(environment, runtime_paths, startup_profile, sqlite_library)
        .await
        .map_err(|error| error.to_string())?;
    // Relax QuickJS wall-clock timeouts inside the instrumented `tt-perf` replay harness so
    // Valgrind Callgrind (~30-100x CPU slowdown) does not falsely expire the 500ms production cap.
    state
        .services
        .runtime
        .prompt_template_service
        .set_timeouts(Duration::from_secs(30), Duration::from_secs(120));
    state
        .services
        .library
        .content_service
        .initialize_default_content("default-user")
        .await
        .map_err(|error| error.to_string())?;
    app.manage(Arc::new(state));
    Ok(())
}

/// Bundled resources read from the checkout through the bundle's own source-to-resource mapping.
struct RepositoryResources {
    mappings: Vec<(String, PathBuf)>,
}

impl RepositoryResources {
    fn load(repo: &Path) -> Result<Self, String> {
        let config_dir = repo.join("src-tauri/crates/tauritavern");
        let config_path = config_dir.join("tauri.conf.json");
        let config: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&config_path)
                .map_err(|error| format!("{}: {error}", config_path.display()))?,
        )
        .map_err(|error| format!("{}: {error}", config_path.display()))?;
        let mappings = config["bundle"]["resources"]
            .as_object()
            .ok_or_else(|| format!("{} maps no bundle resources", config_path.display()))?
            .iter()
            .map(|(source, target)| {
                let target = target
                    .as_str()
                    .ok_or("bundle resource target is not a string")?;
                Ok((target.to_string(), config_dir.join(source)))
            })
            .collect::<Result<_, String>>()?;
        Ok(Self { mappings })
    }
}

impl BundledResources for RepositoryResources {
    fn read_bytes(&self, relative_path: &str) -> Result<Vec<u8>, DomainError> {
        let normalized = normalize_resource_relative_path(relative_path)?;
        let path = self
            .mappings
            .iter()
            .find_map(|(target, source)| Some(source.join(normalized.strip_prefix(target)?)))
            .ok_or_else(|| DomainError::NotFound(format!("Resource not found: {normalized}")))?;
        std::fs::read(path).map_err(|error| map_resource_error(&normalized, error))
    }
}

/// No page hears events, and no archive or LAN peer can be reached.
struct Detached;

fn unreachable_in_replay(what: &str) -> DomainError {
    DomainError::InternalError(format!("{what} is not available in the perf replay"))
}

#[async_trait]
impl DataArchiveFileGateway for Detached {
    fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
        Err(unreachable_in_replay("Data archive import"))
    }

    fn prepare_import_archive(
        &self,
        _archive_path: &Path,
        _archive_is_temporary: bool,
        _job_id: &str,
    ) -> Result<ImportArchiveExecutionRequest, DomainError> {
        Err(unreachable_in_replay("Data archive import"))
    }

    fn prepare_export_archive(
        &self,
        _job_id: &str,
        _protected_paths: &[PathBuf],
    ) -> Result<ExportArchiveExecutionRequest, DomainError> {
        Err(unreachable_in_replay("Data archive export"))
    }

    fn prepare_user_backup_archive(
        &self,
        _handle: &str,
        _include_secrets: bool,
        _protected_paths: &[PathBuf],
    ) -> Result<UserBackupArchiveTarget, DomainError> {
        Err(unreachable_in_replay("User backup"))
    }

    fn cleanup_directory(&self, _path: &Path) {}

    fn cleanup_export(&self, _archive_path: &Path) -> Result<(), DomainError> {
        Ok(())
    }

    async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
        Err(unreachable_in_replay("Data archive import"))
    }
}

#[async_trait]
impl SyncHostEvents for Detached {
    fn publish_sync_job(&self, _event: SyncJobEvent) {}

    fn publish_automation_status(&self, _status: SyncAutomationStatus) {}

    fn publish_automation_toast(&self, _event: SyncAutomationToastEvent) {}

    fn report_lan_server_error(&self, _message: String) {}

    fn pairing_completed(&self) {}

    async fn set_lan_discovery_enabled(&self, _enabled: bool) -> Result<(), DomainError> {
        Err(unreachable_in_replay("LAN discovery"))
    }

    fn publish_lan_devices_changed(&self, _devices: Vec<LanDiscoveredDevice>) {}
}

impl LocalModelDownloadEventPublisher for Detached {
    fn publish_local_model_download(&self, _event: LocalModelDownloadEvent) {}
}

#[async_trait]
impl PairingApproval for Detached {
    async fn request(&self, _request: LanPairingApprovalRequest) -> Result<bool, DomainError> {
        Err(unreachable_in_replay("LAN pairing"))
    }

    async fn claim(&self, _request_id: &str) -> Result<LanPairingApprovalRequest, DomainError> {
        Err(unreachable_in_replay("LAN pairing"))
    }

    async fn confirm(&self, _request_id: &str, _accept: bool) -> Result<(), DomainError> {
        Err(unreachable_in_replay("LAN pairing"))
    }

    async fn cancel_all(&self) {}
}
