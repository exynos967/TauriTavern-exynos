use std::sync::Arc;

use tauri::{State, WebviewWindow};

use crate::app::AppState;
use crate::app::dev_observability::DevObservabilityHub;
use crate::presentation::commands::helpers::{
    ensure_ios_policy_allows, log_command, map_command_error,
};
use crate::presentation::commands::keys_exposure::ensure_keys_exposure_consent;
use crate::presentation::commands::request_proxy::ensure_request_proxy_consent;
use crate::presentation::commands::user_endpoint_access::ensure_user_endpoint_access;
use crate::presentation::errors::CommandError;
use tt_application::dto::settings_dto::{
    CommitSettingsSectionsRequestDto, CommitSettingsSectionsResultDto, RequestProxySettingsDto,
    SettingsSnapshotDto, TauriTavernSettingsDto, UpdateTauriTavernSettingsDto,
};
use tt_application::services::host_resource_service::HostResourceService;
use tt_contracts::chat::ChatBackupStorageStats;

#[tauri::command]
pub async fn get_tauritavern_settings(
    app_state: State<'_, Arc<AppState>>,
) -> Result<TauriTavernSettingsDto, CommandError> {
    log_command("get_tauritavern_settings");

    app_state
        .services
        .library
        .settings_service
        .get_tauritavern_settings()
        .await
        .map_err(map_command_error("Failed to get TauriTavern settings"))
}

#[tauri::command]
pub async fn get_chat_backup_storage_stats(
    app_state: State<'_, Arc<AppState>>,
) -> Result<Option<ChatBackupStorageStats>, CommandError> {
    log_command("get_chat_backup_storage_stats");

    app_state
        .services
        .library
        .settings_service
        .get_chat_backup_storage_stats()
        .await
        .map_err(map_command_error("Failed to get chat backup storage stats"))
}

#[derive(serde::Deserialize)]
pub struct CompilerCredential {
    locale: String,
    api_key: String,
}

async fn apply_tauritavern_settings_update(
    mut dto: UpdateTauriTavernSettingsDto,
    credential: Option<CompilerCredential>,
    window: &WebviewWindow,
    app_state: &Arc<AppState>,
    observability: &Arc<DevObservabilityHub>,
    host_resources: &Arc<HostResourceService>,
    on_updated: impl FnOnce(&TauriTavernSettingsDto),
) -> Result<TauriTavernSettingsDto, CommandError> {
    log_command("update_tauritavern_settings");

    // Only host-issued secret IDs can enter the saved configuration.
    if let Some(api) = dto.world_compiler.as_mut().and_then(|wc| wc.api.as_mut())
        && !api.base_url.trim().is_empty()
    {
        let endpoint = api.normalize()?;
        let locale = credential.as_ref().map_or("en", |c| c.locale.as_str());
        ensure_user_endpoint_access(
            Some(&endpoint),
            locale,
            window,
            &app_state.services.platform.user_endpoint_access_service,
        )
        .await?;
        api.secret_id.clear();
        if let Some(key) = credential
            .as_ref()
            .map(|c| c.api_key.trim())
            .filter(|s| !s.is_empty())
        {
            api.secret_id = app_state
                .services
                .library
                .secret_service
                .write_secret(&api.secret_slot(), key, Some("World Compiler"))
                .await?;
        }
    }

    let agent_retention_settings_updated = has_agent_retention_settings_update(&dto);
    let embedding_route_updated = dto.world_compiler.as_ref().is_some_and(|wc| {
        wc.embedding_source.is_some()
            || wc.api.is_some()
            || wc.local_embedding_model.is_some()
            || wc.mode.is_some()
            || wc.auto_vector_index_enabled == Some(false)
    });

    let settings = app_state
        .services
        .library
        .settings_service
        .update_tauritavern_settings(dto)
        .await
        .map_err(map_command_error("Failed to update TauriTavern settings"))?;

    if embedding_route_updated {
        app_state
            .services
            .library
            .world_compiler_service
            .invalidate_embedding_route();
    }
    on_updated(&settings);
    host_resources.set_avatar_persona_original_images_enabled(
        settings.avatar_persona_original_images_enabled,
    );
    observability.apply_llm_api_log_retention(settings.dev.llm_api_keep);

    if agent_retention_settings_updated {
        app_state
            .services
            .runtime
            .agent_run_retention_automation_service
            .notify_settings_changed();
    }

    Ok(settings)
}

#[cfg(target_os = "windows")]
#[tauri::command]
pub async fn update_tauritavern_settings(
    dto: UpdateTauriTavernSettingsDto,
    credential: Option<CompilerCredential>,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
    observability: State<'_, Arc<DevObservabilityHub>>,
    host_resources: State<'_, Arc<HostResourceService>>,
    tray_state: State<'_, Arc<crate::presentation::windows_tray::WindowsTrayState>>,
) -> Result<TauriTavernSettingsDto, CommandError> {
    apply_tauritavern_settings_update(
        dto,
        credential,
        &window,
        &app_state,
        &observability,
        &host_resources,
        |settings| tray_state.set_close_to_tray_on_close(settings.close_to_tray_on_close),
    )
    .await
}

#[cfg(not(target_os = "windows"))]
#[tauri::command]
pub async fn update_tauritavern_settings(
    dto: UpdateTauriTavernSettingsDto,
    credential: Option<CompilerCredential>,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
    observability: State<'_, Arc<DevObservabilityHub>>,
    host_resources: State<'_, Arc<HostResourceService>>,
) -> Result<TauriTavernSettingsDto, CommandError> {
    apply_tauritavern_settings_update(
        dto,
        credential,
        &window,
        &app_state,
        &observability,
        &host_resources,
        |_| {},
    )
    .await
}

#[tauri::command]
pub async fn set_keys_exposure(
    allowed: bool,
    locale: String,
    app_state: State<'_, Arc<AppState>>,
    window: WebviewWindow,
) -> Result<(), CommandError> {
    log_command(format!("set_keys_exposure {allowed}"));

    if allowed {
        ensure_keys_exposure_consent(&window, &locale).await?;
    }
    app_state
        .services
        .library
        .settings_service
        .set_keys_exposure(allowed)
        .await
        .map_err(map_command_error("Failed to set keys exposure"))
}

#[tauri::command]
pub async fn set_request_proxy(
    settings: RequestProxySettingsDto,
    locale: String,
    app_state: State<'_, Arc<AppState>>,
    window: WebviewWindow,
) -> Result<(), CommandError> {
    log_command("set_request_proxy");

    let proxy = settings;
    if proxy.enabled {
        ensure_ios_policy_allows(
            &app_state.ios_policy,
            app_state.ios_policy.capabilities.network.request_proxy,
            "network.request_proxy",
        )?;
    }
    if let Some(server) = proxy
        .proxy_url()
        .map_err(map_command_error("Failed to set request proxy"))?
    {
        ensure_request_proxy_consent(&window, &locale, &server).await?;
    }
    app_state
        .services
        .library
        .settings_service
        .set_request_proxy(proxy)
        .await
        .map_err(map_command_error("Failed to set request proxy"))
}

#[tauri::command]
pub async fn commit_settings_sections(
    request: CommitSettingsSectionsRequestDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<CommitSettingsSectionsResultDto, CommandError> {
    log_command("commit_settings_sections");

    app_state
        .services
        .library
        .settings_service
        .commit_sections(request)
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn get_sillytavern_settings(
    app_state: State<'_, Arc<AppState>>,
) -> Result<tauri::ipc::Response, CommandError> {
    let result = app_state
        .services
        .library
        .settings_service
        .get_sillytavern_settings()
        .await
        .map_err(map_command_error("Failed to get SillyTavern settings"))?;
    Ok(tauri::ipc::Response::new(result.bytes.to_vec()))
}

#[tauri::command]
pub async fn create_settings_snapshot(
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command("create_settings_snapshot");

    app_state
        .services
        .library
        .settings_service
        .create_snapshot()
        .await
        .map_err(map_command_error("Failed to create settings snapshot"))
}

#[tauri::command]
pub async fn get_settings_snapshots(
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<SettingsSnapshotDto>, CommandError> {
    log_command("get_settings_snapshots");

    app_state
        .services
        .library
        .settings_service
        .get_snapshots()
        .await
        .map_err(map_command_error("Failed to get settings snapshots"))
}

#[tauri::command]
pub async fn load_settings_snapshot(
    name: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<tauri::ipc::Response, CommandError> {
    log_command(format!("load_settings_snapshot - {}", name));

    app_state
        .services
        .library
        .settings_service
        .load_snapshot(&name)
        .await
        .map(tauri::ipc::Response::new)
        .map_err(map_command_error("Failed to load settings snapshot"))
}

#[tauri::command]
pub async fn restore_settings_snapshot(
    name: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("restore_settings_snapshot - {}", name));

    app_state
        .services
        .library
        .settings_service
        .restore_snapshot(&name)
        .await
        .map_err(map_command_error("Failed to restore settings snapshot"))
}

fn has_agent_retention_settings_update(dto: &UpdateTauriTavernSettingsDto) -> bool {
    dto.agent
        .as_ref()
        .and_then(|agent| agent.retention.as_ref())
        .is_some()
}
