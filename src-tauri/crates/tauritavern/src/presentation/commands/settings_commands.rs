use std::future::Future;
use std::sync::Arc;

use tauri::{Manager, State, WebviewWindow};
use tokio::sync::Mutex;

use crate::app::AppState;
use crate::app::dev_observability::DevObservabilityHub;
use crate::platform::page_proxy;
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
use tt_contracts::page_proxy::PageProxyStatus;
use tt_domain::models::request_proxy::RequestProxy;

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
) -> Result<PageProxyStatus, CommandError> {
    log_command("set_request_proxy");

    if settings.enabled {
        ensure_ios_policy_allows(
            &app_state.ios_policy,
            app_state.ios_policy.capabilities.network.request_proxy,
            "network.request_proxy",
        )?;
    }
    if let Some(RequestProxy { server, .. }) = settings
        .proxy()
        .map_err(map_command_error("Failed to set request proxy"))?
    {
        ensure_request_proxy_consent(&window, &locale, &server).await?;
    }
    apply_request_proxy_update(
        &app_state.request_proxy_apply_lock,
        || async {
            app_state
                .services
                .library
                .settings_service
                .set_request_proxy(settings.clone())
                .await
                .map_err(map_command_error("Failed to set request proxy"))
        },
        || page_proxy::apply(window.app_handle(), &settings),
    )
    .await
}

async fn apply_request_proxy_update<PersistFn, PersistFut, ApplyPageFn, ApplyPageFut, PageErr>(
    apply_lock: &Mutex<()>,
    persist_and_apply_backend: PersistFn,
    apply_page_proxy: ApplyPageFn,
) -> Result<PageProxyStatus, CommandError>
where
    PersistFn: FnOnce() -> PersistFut,
    PersistFut: Future<Output = Result<(), CommandError>>,
    ApplyPageFn: FnOnce() -> ApplyPageFut,
    ApplyPageFut: Future<Output = Result<PageProxyStatus, PageErr>>,
    PageErr: std::fmt::Display,
{
    let _serial = apply_lock.lock().await;
    persist_and_apply_backend().await?;
    match apply_page_proxy().await {
        Ok(status) => Ok(status),
        Err(error) => {
            tracing::warn!(
                %error,
                "Saved request proxy settings and updated backend HTTP pool, but failed to apply them to the page"
            );
            Ok(PageProxyStatus::ApplyFailed)
        }
    }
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
pub async fn get_world_names(
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<String>, CommandError> {
    log_command("get_world_names");

    app_state
        .services
        .library
        .settings_service
        .get_world_names()
        .await
        .map_err(map_command_error("Failed to get world names"))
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::{Mutex, Notify};
    use tt_contracts::page_proxy::PageProxyStatus;
    use tt_domain::errors::DomainError;

    use super::apply_request_proxy_update;
    use crate::presentation::errors::CommandError;

    #[tokio::test]
    async fn request_proxy_page_apply_failure_reports_apply_failed_after_persistence() {
        let lock = Mutex::new(());
        let status = apply_request_proxy_update(
            &lock,
            || async { Ok(()) },
            || async {
                Err::<PageProxyStatus, _>(DomainError::InternalError("webview busy".into()))
            },
        )
        .await
        .expect("persisted update must not masquerade as save failure");

        assert_eq!(status, PageProxyStatus::ApplyFailed);
    }

    #[tokio::test]
    async fn request_proxy_persistence_failure_returns_err_and_skips_page_apply() {
        let lock = Mutex::new(());
        let page_called = AtomicBool::new(false);
        let result = apply_request_proxy_update(
            &lock,
            || async { Err(CommandError::InternalServerError("disk full".to_string())) },
            || async {
                page_called.store(true, Ordering::SeqCst);
                Ok::<PageProxyStatus, DomainError>(PageProxyStatus::Applied)
            },
        )
        .await;

        assert!(result.is_err());
        assert!(!page_called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn concurrent_request_proxy_updates_serialize_persist_and_page_apply() {
        let lock = Arc::new(Mutex::new(()));
        let trace = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let first_in_page_apply = Arc::new(Notify::new());
        let release_first_page_apply = Arc::new(Notify::new());

        let first = {
            let lock = Arc::clone(&lock);
            let trace = Arc::clone(&trace);
            let first_in_page_apply = Arc::clone(&first_in_page_apply);
            let release_first_page_apply = Arc::clone(&release_first_page_apply);
            tokio::spawn(async move {
                apply_request_proxy_update(
                    &lock,
                    || async {
                        trace.lock().await.push("persist_A");
                        Ok(())
                    },
                    || async {
                        trace.lock().await.push("page_start_A");
                        first_in_page_apply.notify_one();
                        release_first_page_apply.notified().await;
                        trace.lock().await.push("page_end_A");
                        Ok::<PageProxyStatus, DomainError>(PageProxyStatus::Applied)
                    },
                )
                .await
            })
        };

        first_in_page_apply.notified().await;

        let second = {
            let lock = Arc::clone(&lock);
            let trace = Arc::clone(&trace);
            tokio::spawn(async move {
                apply_request_proxy_update(
                    &lock,
                    || async {
                        trace.lock().await.push("persist_B");
                        Ok(())
                    },
                    || async {
                        trace.lock().await.push("page_B");
                        Ok::<PageProxyStatus, DomainError>(PageProxyStatus::Applied)
                    },
                )
                .await
            })
        };

        tokio::task::yield_now().await;
        assert_eq!(
            *trace.lock().await,
            vec!["persist_A", "page_start_A"],
            "second update must wait until first update finishes page application"
        );

        release_first_page_apply.notify_one();

        assert_eq!(first.await.unwrap().unwrap(), PageProxyStatus::Applied);
        assert_eq!(second.await.unwrap().unwrap(), PageProxyStatus::Applied);
        assert_eq!(
            *trace.lock().await,
            vec![
                "persist_A",
                "page_start_A",
                "page_end_A",
                "persist_B",
                "page_B"
            ]
        );
    }
}
