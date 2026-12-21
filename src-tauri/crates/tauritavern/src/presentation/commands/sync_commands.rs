use std::fmt::Display;
use std::sync::Arc;

use qrcode::QrCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{State, WebviewWindow};
use ttsync_contract::dataset::DATASET_POLICY_VERSION;
use ttsync_contract::sync::{OverwritePolicy, SyncMode};
use ttsync_core::dataset::{
    supported_dataset_ids, supported_profile_ids, tauri_tavern_default_selection,
};

use crate::app::AppState;
use crate::presentation::commands::helpers::{
    ensure_ios_policy_allows, log_command, map_command_error, run_json_command, to_json_value,
};
use crate::presentation::commands::sync_pairing::{
    PairingPeer, ask_pairing_consent, ensure_pairing_consent,
};
use crate::presentation::errors::CommandError;
use tt_contracts::sync::SyncOperationOptions;
use tt_contracts::sync_automation::SyncAutomationConfig;
use tt_domain::models::lan_sync::{LanPairTarget, LanSyncPairedDeviceSummary};

#[derive(Debug, Clone, Serialize)]
pub struct SyncDatasetCatalogDto {
    pub policy_version: u32,
    pub supported_dataset_ids: Vec<String>,
    pub supported_profile_ids: Vec<String>,
    pub default_dataset_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LanSyncPairingInfoDto {
    pub address: String,
    pub pair_uri: String,
    pub qr_svg: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LanSyncPairedDeviceDto {
    pub device_id: String,
    pub device_name: String,
    pub last_known_address: Option<String>,
    pub paired_at_ms: u64,
    pub last_sync_ms: Option<u64>,
}

impl From<LanSyncPairedDeviceSummary> for LanSyncPairedDeviceDto {
    fn from(device: LanSyncPairedDeviceSummary) -> Self {
        Self {
            device_id: device.device_id,
            device_name: device.device_name,
            last_known_address: device.last_known_address,
            paired_at_ms: device.paired_at_ms,
            last_sync_ms: device.last_sync_ms,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SyncRequest {
    GetDatasetCatalog,
    LanGetStatus,
    LanStartServer,
    LanStopServer,
    LanGetPairingInfo,
    LanDiscoverDevices,
    LanSetDeviceName {
        name: String,
    },
    LanListDevices,
    #[serde(rename_all = "camelCase")]
    LanRemoveDevice {
        device_id: String,
    },
    #[serde(rename_all = "camelCase")]
    LanSyncFromDevice {
        device_id: String,
        options: SyncOperationOptions,
    },
    #[serde(rename_all = "camelCase")]
    LanPushToDevice {
        device_id: String,
        options: SyncOperationOptions,
    },
    LanSetSyncMode {
        mode: SyncMode,
        persist: bool,
    },
    LanClearSyncModeOverride,
    #[serde(rename_all = "camelCase")]
    LanSetOverwritePolicy {
        overwrite_policy: OverwritePolicy,
    },
    AutomationGetConfig,
    AutomationUpdateConfig {
        config: SyncAutomationConfig,
    },
    AutomationGetStatus,
    TtListServers,
    #[serde(rename_all = "camelCase")]
    TtRemoveServer {
        server_device_id: String,
    },
    #[serde(rename_all = "camelCase")]
    TtPull {
        server_device_id: String,
        mode: SyncMode,
        options: SyncOperationOptions,
    },
    #[serde(rename_all = "camelCase")]
    TtPush {
        server_device_id: String,
        mode: SyncMode,
        options: SyncOperationOptions,
    },
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SyncPairingRequest {
    #[serde(rename_all = "camelCase")]
    LanRequestPairing {
        pair_uri: String,
        locale: String,
    },
    LanConnectAddress {
        address: String,
        locale: String,
    },
    #[serde(rename_all = "camelCase")]
    LanPairDevice {
        device_id: String,
        locale: String,
    },
    #[serde(rename_all = "camelCase")]
    LanReviewPairing {
        request_id: String,
        locale: String,
    },
    #[serde(rename_all = "camelCase")]
    TtPair {
        pair_uri: String,
        locale: String,
    },
}

fn ensure_lan_sync_allowed(app_state: &AppState) -> Result<(), CommandError> {
    ensure_ios_policy_allows(
        &app_state.ios_policy,
        app_state.ios_policy.capabilities.sync.lan,
        "sync.lan",
    )
}

async fn run_lan_json_command<T: Serialize, E, Fut>(
    app_state: &AppState,
    cmd: &str,
    ctx: &str,
    fut: Fut,
) -> Result<Value, CommandError>
where
    E: Display + Into<CommandError>,
    Fut: Future<Output = Result<T, E>>,
{
    log_command(cmd);
    ensure_lan_sync_allowed(app_state)?;
    to_json_value(fut.await.map_err(map_command_error(ctx))?)
}

#[tauri::command]
pub async fn sync_handle(
    request: SyncRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let services = &app_state.services;
    match request {
        SyncRequest::GetDatasetCatalog => {
            log_command("sync_handle:get_dataset_catalog");
            to_json_value(SyncDatasetCatalogDto {
                policy_version: DATASET_POLICY_VERSION,
                supported_dataset_ids: supported_dataset_ids(),
                supported_profile_ids: supported_profile_ids(),
                default_dataset_ids: tauri_tavern_default_selection().dataset_ids,
            })
        }
        SyncRequest::LanGetStatus => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_get_status",
                "Failed to get LAN sync status",
                services.sync.lan_sync_service.get_status(),
            )
            .await
        }
        SyncRequest::LanStartServer => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_start_server",
                "Failed to start LAN sync server",
                services.sync.lan_sync_service.start_server(),
            )
            .await
        }
        SyncRequest::LanStopServer => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_stop_server",
                "Failed to stop LAN sync server",
                services.sync.lan_sync_service.stop_server(),
            )
            .await
        }
        SyncRequest::LanGetPairingInfo => {
            log_command("sync_handle:lan_get_pairing_info");
            ensure_lan_sync_allowed(&app_state)?;
            let info = services
                .sync
                .lan_sync_service
                .get_pairing_info()
                .await
                .and_then(|info| {
                    let qr_svg = generate_qr_svg(&info.pair_uri)?;
                    Ok(LanSyncPairingInfoDto {
                        address: info.address,
                        pair_uri: info.pair_uri,
                        qr_svg,
                    })
                })
                .map_err(map_command_error("Failed to get LAN sync pairing info"))?;
            to_json_value(info)
        }
        SyncRequest::LanDiscoverDevices => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_discover_devices",
                "Failed to discover LAN sync devices",
                services.sync.lan_sync_service.discover_devices(),
            )
            .await
        }
        SyncRequest::LanSetDeviceName { name } => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_set_device_name",
                "Failed to rename this device",
                services.sync.lan_sync_service.set_device_name(&name),
            )
            .await
        }
        SyncRequest::LanListDevices => {
            log_command("sync_handle:lan_list_devices");
            ensure_lan_sync_allowed(&app_state)?;
            let devices: Vec<LanSyncPairedDeviceDto> = services
                .sync
                .lan_sync_service
                .list_paired_devices()
                .await
                .map(|devices| {
                    devices
                        .into_iter()
                        .map(LanSyncPairedDeviceDto::from)
                        .collect()
                })
                .map_err(map_command_error("Failed to list LAN sync devices"))?;
            to_json_value(devices)
        }
        SyncRequest::LanRemoveDevice { device_id } => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_remove_device",
                "Failed to remove LAN sync device",
                services
                    .sync
                    .lan_sync_service
                    .remove_paired_device(&device_id),
            )
            .await
        }
        SyncRequest::LanSyncFromDevice { device_id, options } => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_sync_from_device",
                "Failed to run LAN sync pull",
                services
                    .sync
                    .lan_sync_service
                    .sync_from_device(&device_id, options),
            )
            .await
        }
        SyncRequest::LanPushToDevice { device_id, options } => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_push_to_device",
                "Failed to request LAN sync push",
                services
                    .sync
                    .lan_sync_service
                    .push_to_device(&device_id, options),
            )
            .await
        }
        SyncRequest::LanSetSyncMode { mode, persist } => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_set_sync_mode",
                "Failed to set LAN sync mode",
                services.sync.lan_sync_service.set_sync_mode(mode, persist),
            )
            .await
        }
        SyncRequest::LanClearSyncModeOverride => {
            log_command("sync_handle:lan_clear_sync_mode_override");
            ensure_lan_sync_allowed(&app_state)?;
            services
                .sync
                .lan_sync_service
                .clear_sync_mode_override()
                .await;
            Ok(Value::Null)
        }
        SyncRequest::LanSetOverwritePolicy { overwrite_policy } => {
            run_lan_json_command(
                &app_state,
                "sync_handle:lan_set_overwrite_policy",
                "Failed to set sync overwrite policy",
                services
                    .sync
                    .lan_sync_service
                    .set_overwrite_policy(overwrite_policy),
            )
            .await
        }
        SyncRequest::AutomationGetConfig => {
            run_json_command(
                "sync_handle:automation_get_config",
                "Failed to get sync automation config",
                services.sync.sync_automation_service.get_config(),
            )
            .await
        }
        SyncRequest::AutomationUpdateConfig { config } => {
            run_json_command(
                "sync_handle:automation_update_config",
                "Failed to update sync automation config",
                services.sync.sync_automation_service.update_config(config),
            )
            .await
        }
        SyncRequest::AutomationGetStatus => {
            log_command("sync_handle:automation_get_status");
            to_json_value(services.sync.sync_automation_service.get_status().await)
        }
        SyncRequest::TtListServers => {
            run_json_command(
                "sync_handle:tt_list_servers",
                "Failed to list TT-Sync servers",
                services.sync.tt_sync_service.list_servers(),
            )
            .await
        }
        SyncRequest::TtRemoveServer { server_device_id } => {
            run_json_command(
                "sync_handle:tt_remove_server",
                "Failed to remove TT-Sync server",
                services
                    .sync
                    .tt_sync_service
                    .remove_server(&server_device_id),
            )
            .await
        }
        SyncRequest::TtPull {
            server_device_id,
            mode,
            options,
        } => {
            run_json_command(
                "sync_handle:tt_pull",
                "Failed to run TT-Sync pull",
                services
                    .sync
                    .tt_sync_service
                    .pull(&server_device_id, mode, options),
            )
            .await
        }
        SyncRequest::TtPush {
            server_device_id,
            mode,
            options,
        } => {
            run_json_command(
                "sync_handle:tt_push",
                "Failed to run TT-Sync push",
                services
                    .sync
                    .tt_sync_service
                    .push(&server_device_id, mode, options),
            )
            .await
        }
    }
}

#[tauri::command]
pub async fn sync_pairing_handle(
    request: SyncPairingRequest,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    match request {
        SyncPairingRequest::LanRequestPairing { pair_uri, locale } => {
            log_command("sync_pairing_handle:lan_request_pairing");
            ensure_lan_sync_allowed(&app_state)?;
            let target = app_state
                .services
                .sync
                .lan_sync_service
                .link_pair_target(&pair_uri)
                .await
                .map_err(map_command_error("Failed to request LAN sync pairing"))?;
            let device = pair_confirmed(
                &app_state,
                target,
                &locale,
                &window,
                "Failed to request LAN sync pairing",
            )
            .await?;
            to_json_value(device)
        }
        SyncPairingRequest::LanConnectAddress { address, locale } => {
            log_command("sync_pairing_handle:lan_connect_address");
            ensure_lan_sync_allowed(&app_state)?;
            let Some(target) = app_state
                .services
                .sync
                .lan_sync_service
                .connect_address(&address)
                .await
                .map_err(map_command_error("Failed to connect to LAN device"))?
            else {
                return Ok(Value::Null);
            };
            pair_confirmed(
                &app_state,
                target,
                &locale,
                &window,
                "Failed to connect to LAN device",
            )
            .await?;
            Ok(Value::Null)
        }
        SyncPairingRequest::LanPairDevice { device_id, locale } => {
            log_command("sync_pairing_handle:lan_pair_device");
            ensure_lan_sync_allowed(&app_state)?;
            let target = app_state
                .services
                .sync
                .lan_sync_service
                .nearby_pair_target(&device_id)
                .await
                .map_err(map_command_error("Failed to pair LAN sync device"))?;
            let device = pair_confirmed(
                &app_state,
                target,
                &locale,
                &window,
                "Failed to pair LAN sync device",
            )
            .await?;
            to_json_value(device)
        }
        SyncPairingRequest::LanReviewPairing { request_id, locale } => {
            log_command("sync_pairing_handle:lan_review_pairing");
            ensure_lan_sync_allowed(&app_state)?;
            let service = &app_state.services.sync.lan_sync_service;
            let req = service
                .claim_pairing_request(&request_id)
                .await
                .map_err(map_command_error("Failed to review LAN sync pairing"))?;
            let accepted = ask_pairing_consent(
                &window,
                &locale,
                PairingPeer::LanDevice {
                    name: Some(&req.peer_device_name),
                    host: &req.peer_ip,
                },
            )
            .await?;
            service
                .confirm_pairing(&request_id, accepted)
                .await
                .map_err(map_command_error("Failed to review LAN sync pairing"))?;
            Ok(Value::Null)
        }
        SyncPairingRequest::TtPair { pair_uri, locale } => {
            log_command("sync_pairing_handle:tt_pair");
            let service = &app_state.services.sync.tt_sync_service;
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
            let paired = service
                .pair(target)
                .await
                .map_err(map_command_error("Failed to pair TT-Sync server"))?;
            to_json_value(paired)
        }
    }
}

async fn pair_confirmed(
    app_state: &AppState,
    target: LanPairTarget,
    locale: &str,
    window: &WebviewWindow,
    failure: &str,
) -> Result<LanSyncPairedDeviceDto, CommandError> {
    ensure_pairing_consent(
        window,
        locale,
        PairingPeer::LanDevice {
            name: target.device_name.as_deref(),
            host: &target.host,
        },
    )
    .await?;
    app_state
        .services
        .sync
        .lan_sync_service
        .pair(target)
        .await
        .map(LanSyncPairedDeviceDto::from)
        .map_err(map_command_error(failure))
}

fn generate_qr_svg(text: &str) -> Result<String, tt_domain::errors::DomainError> {
    let code = QrCode::new(text.as_bytes())
        .map_err(|error| tt_domain::errors::DomainError::InternalError(error.to_string()))?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(200, 200)
        .build())
}
