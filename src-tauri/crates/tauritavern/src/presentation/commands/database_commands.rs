use std::sync::Arc;

use tauri::State;
use tt_contracts::database::{DatabaseRequest, DatabaseResponse};

use crate::app::AppState;
use crate::presentation::commands::helpers::map_command_error;
use crate::presentation::errors::CommandError;

const RESERVED_NAMESPACE_PREFIX: &str = "tt_";

pub(crate) fn validate_external_database_request(
    request: &DatabaseRequest,
) -> Result<(), CommandError> {
    let namespace = match request {
        DatabaseRequest::Open { namespace, .. }
        | DatabaseRequest::Close { namespace }
        | DatabaseRequest::Execute { namespace, .. } => Some(namespace.as_str()),
        DatabaseRequest::ListNamespaces | DatabaseRequest::FlushAll | DatabaseRequest::CloseAll => {
            None
        }
    };
    if let Some(ns) = namespace
        && ns.starts_with(RESERVED_NAMESPACE_PREFIX)
    {
        return Err(CommandError::BadRequest(format!(
            "database.reserved_namespace: namespace `{ns}` is reserved for internal system use"
        )));
    }
    Ok(())
}

pub(crate) fn filter_external_database_response(response: DatabaseResponse) -> DatabaseResponse {
    match response {
        DatabaseResponse::Namespaces(namespaces) => DatabaseResponse::Namespaces(
            namespaces
                .into_iter()
                .filter(|ns| !ns.starts_with(RESERVED_NAMESPACE_PREFIX))
                .collect(),
        ),
        other => other,
    }
}

#[tauri::command]
pub async fn database_handle(
    request: DatabaseRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<DatabaseResponse, CommandError> {
    validate_external_database_request(&request)?;
    let response = app_state
        .services
        .platform
        .database_service
        .execute(request)
        .await
        .map_err(map_command_error("Database request failed"))?;
    Ok(filter_external_database_response(response))
}
