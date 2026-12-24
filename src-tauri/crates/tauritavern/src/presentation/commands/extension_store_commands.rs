use std::sync::Arc;

use serde::Serialize;
use tauri::{Manager, ResourceId, Runtime, State, Webview};
use tt_contracts::extension_store::{EntryKind, ExtensionStoreNamespaceUsage};

use super::byte_reader_commands::ByteResource;
use super::helpers::{log_command, map_command_error};
use crate::app::AppState;
use crate::presentation::errors::CommandError;

const READ_CHUNK_BYTES: usize = 512 * 1024;

#[tauri::command]
pub async fn list_extension_store_namespaces(
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<ExtensionStoreNamespaceUsage>, CommandError> {
    log_command("list_extension_store_namespaces");
    app_state
        .services
        .library
        .extension_store_service
        .list_namespaces()
        .await
        .map_err(map_command_error(
            "Failed to list extension store namespaces",
        ))
}

#[tauri::command]
pub async fn delete_extension_store_namespace(
    namespace: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<bool, CommandError> {
    log_command(format!("delete_extension_store_namespace {namespace}"));
    app_state
        .services
        .library
        .extension_store_service
        .delete_namespace(&namespace)
        .await
        .map_err(map_command_error(
            "Failed to delete extension store namespace",
        ))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenEntryResponse {
    reader_id: ResourceId,
    mime_type: String,
}

#[tauri::command]
pub async fn open_extension_store_entry<R: Runtime>(
    namespace: String,
    key: String,
    table: Option<String>,
    kind: EntryKind,
    webview: Webview<R>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Option<OpenEntryResponse>, CommandError> {
    log_command(format!(
        "open_extension_store_entry {}:{}/{} ({kind:?})",
        namespace,
        table.as_deref().unwrap_or("main"),
        key,
    ));
    let Some(reader) = app_state
        .services
        .library
        .extension_store_service
        .open_entry(&namespace, table.as_deref(), &key, kind)
        .await
        .map_err(map_command_error("Failed to open extension store entry"))?
    else {
        return Ok(None);
    };
    let mime_type = match kind {
        EntryKind::Json => "application/json".to_string(),
        EntryKind::Blob => mime_guess::from_path(&key)
            .first_or_octet_stream()
            .essence_str()
            .to_string(),
    };
    let reader_id = webview
        .resources_table()
        .add(ByteResource::new(reader, READ_CHUNK_BYTES));
    Ok(Some(OpenEntryResponse {
        reader_id,
        mime_type,
    }))
}

#[tauri::command]
pub async fn rename_extension_store_key(
    namespace: String,
    key: String,
    new_key: String,
    table: Option<String>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!(
        "rename_extension_store_key {}:{}/{} -> {}",
        namespace,
        table.as_deref().unwrap_or("main"),
        key,
        new_key,
    ));
    app_state
        .services
        .library
        .extension_store_service
        .rename_json_key(&namespace, table.as_deref(), &key, &new_key)
        .await
        .map_err(map_command_error(
            "Failed to rename extension store JSON key",
        ))
}

#[tauri::command]
pub async fn delete_extension_store_entry(
    namespace: String,
    key: String,
    table: Option<String>,
    kind: EntryKind,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!(
        "delete_extension_store_entry {}:{}/{} ({kind:?})",
        namespace,
        table.as_deref().unwrap_or("main"),
        key,
    ));
    app_state
        .services
        .library
        .extension_store_service
        .delete_entry(&namespace, table.as_deref(), &key, kind)
        .await
        .map_err(map_command_error("Failed to delete extension store entry"))
}

#[tauri::command]
pub async fn list_extension_store_keys(
    namespace: String,
    table: Option<String>,
    kind: EntryKind,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<String>, CommandError> {
    log_command(format!(
        "list_extension_store_keys {}:{} ({kind:?})",
        namespace,
        table.as_deref().unwrap_or("main"),
    ));
    app_state
        .services
        .library
        .extension_store_service
        .list_keys(&namespace, table.as_deref(), kind)
        .await
        .map_err(map_command_error("Failed to list extension store keys"))
}

#[tauri::command]
pub async fn list_extension_store_tables(
    namespace: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Vec<String>, CommandError> {
    log_command(format!("list_extension_store_tables {namespace}"));
    app_state
        .services
        .library
        .extension_store_service
        .list_tables(&namespace)
        .await
        .map_err(map_command_error("Failed to list extension store tables"))
}

#[tauri::command]
pub async fn delete_extension_store_table(
    namespace: String,
    table: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    log_command(format!("delete_extension_store_table {namespace}:{table}"));
    app_state
        .services
        .library
        .extension_store_service
        .delete_table(&namespace, &table)
        .await
        .map_err(map_command_error("Failed to delete extension store table"))
}
