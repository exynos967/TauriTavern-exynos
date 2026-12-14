use std::sync::Arc;

use tauri::{State, WebviewWindow};
use ttsync_contract::sync::SyncMode;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::commands::sync_pairing::{PairingPeer, ensure_pairing_consent};
use crate::presentation::errors::CommandError;
use tt_contracts::sync::{SyncJobReport, SyncOperationOptions};
use tt_domain::models::tt_sync::TtSyncPairedServer;

#[tauri::command]
pub async fn tt_sync_pair(
    app_state: State<'_, Arc<AppState>>,
    pair_uri: String,
    locale: String,
    window: WebviewWindow,
) -> Result<TtSyncPairedServer, CommandError> {
    log_command("tt_sync_pair");

    let service = &app_state.services.tt_sync_service;
    let target = service
        .resolve_pairing(&pair_uri)
        .map_err(map_command_error("Failed to pair TT-Sync server"))?;
    ensure_pairing_consent(
        &window,
        &locale,
        PairingPeer::SyncServer {
            origin: &target.server_origin,
        },
    )
    .await?;
    service
        .pair(target)
        .await
        .map_err(map_command_error("Failed to pair TT-Sync server"))
}

#[tauri::command]
pub async fn tt_sync_list_servers(
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<TtSyncPairedServer>, CommandError> {
    log_command("tt_sync_list_servers");

    app_state
        .services
        .tt_sync_service
        .list_servers()
        .await
        .map_err(map_command_error("Failed to list TT-Sync servers"))
}

#[tauri::command]
pub async fn tt_sync_remove_server(
    app_state: State<'_, Arc<AppState>>,
    server_device_id: String,
) -> Result<(), CommandError> {
    log_command("tt_sync_remove_server");

    app_state
        .services
        .tt_sync_service
        .remove_server(&server_device_id)
        .await
        .map_err(map_command_error("Failed to remove TT-Sync server"))
}

#[tauri::command]
pub async fn tt_sync_pull(
    app_state: State<'_, Arc<AppState>>,
    server_device_id: String,
    mode: SyncMode,
    options: SyncOperationOptions,
) -> Result<SyncJobReport, CommandError> {
    log_command("tt_sync_pull");

    app_state
        .services
        .tt_sync_service
        .pull(&server_device_id, mode, options)
        .await
        .map_err(map_command_error("Failed to run TT-Sync pull"))
}

#[tauri::command]
pub async fn tt_sync_push(
    app_state: State<'_, Arc<AppState>>,
    server_device_id: String,
    mode: SyncMode,
    options: SyncOperationOptions,
) -> Result<SyncJobReport, CommandError> {
    log_command("tt_sync_push");

    app_state
        .services
        .tt_sync_service
        .push(&server_device_id, mode, options)
        .await
        .map_err(map_command_error("Failed to run TT-Sync push"))
}
