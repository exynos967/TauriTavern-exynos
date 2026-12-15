use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Timelike, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use tokio::fs;

use crate::commit_stage::{CommitSession, CommitSessions, PageGeneration};
use crate::extension_store_json;
use crate::file_system::replace_file_blocking;
use crate::sqlite::{SqliteLibrary, map_sqlite_error, now_epoch_ms};
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::extension_store::{EntryKind, WriteOperation};
use tt_domain::errors::DomainError;
use tt_domain::models::filename::sanitize_filename;
use tt_domain::models::group::Group;
use tt_domain::models::llm_connection::{
    LLM_CONNECTION_KIND, LLM_CONNECTION_SCHEMA_VERSION, LlmConnectionDefinition, LlmConnectionId,
    LlmConnectionSummary,
};
use tt_domain::models::mcp::{
    McpEndpoint, McpProtocolVersionPreference, McpRegistrationId, McpServerRegistration,
    McpServerState, McpToolPermission,
};
use tt_domain::models::quick_reply::QuickReplySet;
use tt_domain::models::secret::{SecretEntry, SecretKeys, Secrets};
use tt_domain::models::theme::Theme;
use tt_domain::models::tool::ToolDescriptionOverride;
use tt_ports::byte_reader::ByteReader;
use tt_ports::mcp::McpDiscoveryResult;
use tt_ports::repositories::extension_store_repository::ExtensionStoreRepository;
use tt_ports::repositories::group_repository::GroupRepository;
use tt_ports::repositories::llm_connection_repository::LlmConnectionRepository;
use tt_ports::repositories::mcp_server_repository::{
    McpRegistrationScan, McpRegistrationStorageIssue, McpServerRepository,
};
use tt_ports::repositories::prompt_cache_repository::{
    PromptCacheKey, PromptCacheRepository, PromptDigestSnapshot,
};
use tt_ports::repositories::quick_reply_repository::QuickReplyRepository;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::theme_repository::ThemeRepository;

// ============================================================================
// ThemeRepository
// ============================================================================

pub struct SqliteThemeRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteThemeRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }

    fn normalize_key(name: &str) -> Result<String, DomainError> {
        let sanitized = sanitize_filename(&format!("{name}.json"));
        let stem = sanitized.strip_suffix(".json").unwrap_or(&sanitized);
        if stem.is_empty() {
            return Err(DomainError::InvalidData(
                "Theme name is invalid for storage".to_string(),
            ));
        }
        Ok(stem.to_owned())
    }
}

#[async_trait]
impl ThemeRepository for SqliteThemeRepository {
    async fn save_theme(&self, theme: &Theme) -> Result<(), DomainError> {
        let key = Self::normalize_key(&theme.name)?;
        let raw_json = String::from_utf8(theme.data.to_pretty_vec())
            .map_err(|e| DomainError::InvalidData(format!("Theme JSON is not valid UTF-8: {e}")))?;
        let now = now_epoch_ms();
        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO themes (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                    params![key, raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Failed to save theme", e))?;
                Ok(())
            })
            .await
    }

    async fn delete_theme(&self, name: &str) -> Result<(), DomainError> {
        let key = Self::normalize_key(name)?;
        let display_name = name.to_owned();
        self.library
            .write_async(move |conn| {
                let deleted = conn
                    .execute("DELETE FROM themes WHERE name = ?1", [key])
                    .map_err(|e| map_sqlite_error("Failed to delete theme", e))?;
                if deleted == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Theme not found: {}",
                        display_name
                    )));
                }
                Ok(())
            })
            .await
    }
}

// ============================================================================
// QuickReplyRepository
// ============================================================================

pub struct SqliteQuickReplyRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteQuickReplyRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }

    fn normalize_key(name: &str) -> Result<String, DomainError> {
        let sanitized = sanitize_filename(&format!("{name}.json"));
        let stem = sanitized.strip_suffix(".json").unwrap_or(&sanitized);
        if stem.is_empty() {
            return Err(DomainError::InvalidData(
                "Quick Reply set name is invalid".to_string(),
            ));
        }
        Ok(stem.to_owned())
    }
}

#[async_trait]
impl QuickReplyRepository for SqliteQuickReplyRepository {
    async fn save_quick_reply_set(&self, set: &QuickReplySet) -> Result<(), DomainError> {
        let key = Self::normalize_key(&set.name)?;
        let raw_json = String::from_utf8(set.data.to_pretty_vec()).map_err(|e| {
            DomainError::InvalidData(format!("Quick reply JSON is not valid UTF-8: {e}"))
        })?;
        let now = now_epoch_ms();
        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO quick_replies (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                    params![key, raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Failed to save quick reply set", e))?;
                Ok(())
            })
            .await
    }

    async fn delete_quick_reply_set(&self, name: &str) -> Result<(), DomainError> {
        let key = Self::normalize_key(name)?;
        self.library
            .write_async(move |conn| {
                conn.execute("DELETE FROM quick_replies WHERE name = ?1", [key])
                    .map_err(|e| map_sqlite_error("Failed to delete quick reply set", e))?;
                Ok(())
            })
            .await
    }
}

// ============================================================================
// PromptCacheRepository
// ============================================================================

pub struct SqlitePromptCacheRepository {
    library: Arc<SqliteLibrary>,
}

impl SqlitePromptCacheRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }

    fn cache_key(key: PromptCacheKey) -> String {
        match key {
            PromptCacheKey::Claude => "claude".to_string(),
            PromptCacheKey::OpenRouterClaude => "openrouter-claude".to_string(),
            PromptCacheKey::ElectronHubClaude => "electronhub-claude".to_string(),
            PromptCacheKey::VertexAiClaude { scope } => format!("vertexai-claude-{scope}"),
            PromptCacheKey::CustomClaudeMessages { scope } => {
                format!("custom-claude-messages-{scope}")
            }
        }
    }
}

#[async_trait]
impl PromptCacheRepository for SqlitePromptCacheRepository {
    async fn load_prompt_digests(
        &self,
        key: PromptCacheKey,
    ) -> Result<Option<PromptDigestSnapshot>, DomainError> {
        let cache_key = Self::cache_key(key);
        self.library
            .read_async(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM prompt_cache WHERE cache_key = ?1",
                        [&cache_key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Failed to load prompt cache", e))?;
                match raw {
                    Some(text) => serde_json::from_str(&text).map(Some).map_err(|e| {
                        DomainError::InvalidData(format!(
                            "Invalid prompt cache JSON for {cache_key}: {e}"
                        ))
                    }),
                    None => Ok(None),
                }
            })
            .await
    }

    async fn save_prompt_digests(
        &self,
        key: PromptCacheKey,
        snapshot: PromptDigestSnapshot,
    ) -> Result<(), DomainError> {
        let cache_key = Self::cache_key(key);
        let raw_json = serde_json::to_string(&snapshot).map_err(|e| {
            DomainError::InvalidData(format!("Failed to serialize prompt cache snapshot: {e}"))
        })?;
        let now = now_epoch_ms();
        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO prompt_cache (cache_key, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                    params![cache_key, raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Failed to save prompt cache", e))?;
                Ok(())
            })
            .await
    }
}

// ============================================================================
// SecretRepository
// ============================================================================

pub struct SqliteSecretRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteSecretRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }

    fn deserialize_compat(raw: Value) -> Result<(Secrets, bool), DomainError> {
        let mut secrets = Secrets::new();
        let mut migrated = false;

        let Value::Object(entries) = raw else {
            return Err(DomainError::InvalidData(
                "Invalid secrets JSON: root must be a JSON object".to_string(),
            ));
        };

        for (key, value) in entries {
            if key == SecretKeys::MIGRATED {
                continue;
            }
            match value {
                Value::Array(array) => {
                    let mut normalized = Vec::new();
                    for item in array {
                        if let Ok(entry) = serde_json::from_value::<SecretEntry>(item) {
                            normalized.push(entry);
                        }
                    }
                    if !normalized.is_empty() {
                        Secrets::normalize_entries(&mut normalized);
                        secrets.secrets.insert(key, normalized);
                    }
                }
                Value::String(legacy) if !legacy.trim().is_empty() => {
                    secrets.write_secret(key.clone(), legacy, key);
                    migrated = true;
                }
                _ => {}
            }
        }
        Ok((secrets, migrated))
    }

    fn load_in_tx(tx: &rusqlite::Transaction<'_>) -> Result<Secrets, DomainError> {
        let raw: Option<String> = tx
            .query_row("SELECT raw_json FROM secrets WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|e| map_sqlite_error("Failed to query secrets", e))?;

        let Some(text) = raw else {
            let empty = Secrets::new();
            Self::save_in_tx(tx, &empty)?;
            return Ok(empty);
        };

        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| DomainError::InvalidData(format!("Invalid secrets JSON: {e}")))?;
        let (secrets, migrated) = Self::deserialize_compat(parsed)?;
        if migrated {
            Self::save_in_tx(tx, &secrets)?;
        }
        Ok(secrets)
    }

    fn save_in_tx(tx: &rusqlite::Transaction<'_>, secrets: &Secrets) -> Result<(), DomainError> {
        let raw_json = serde_json::to_string(secrets)
            .map_err(|e| DomainError::InternalError(format!("Failed to serialize secrets: {e}")))?;
        let now = now_epoch_ms();
        tx.execute(
            "INSERT OR REPLACE INTO secrets (id, raw_json, updated_at_ms) VALUES (1, ?1, ?2)",
            params![raw_json, now],
        )
        .map_err(|e| map_sqlite_error("Failed to persist secrets", e))?;
        Ok(())
    }
}

#[async_trait]
impl SecretRepository for SqliteSecretRepository {
    async fn save(&self, secrets: &Secrets) -> Result<(), DomainError> {
        let secrets = secrets.clone();
        self.library
            .tx_async(move |tx| Self::save_in_tx(tx, &secrets))
            .await
    }

    async fn load(&self) -> Result<Secrets, DomainError> {
        self.library.tx_async(Self::load_in_tx).await
    }

    async fn clear_cache(&self) -> Result<(), DomainError> {
        Ok(())
    }

    async fn write_secret(
        &self,
        key: &str,
        value: &str,
        label: &str,
    ) -> Result<String, DomainError> {
        let key = key.to_owned();
        let value = value.to_owned();
        let label = label.to_owned();
        self.library
            .tx_async(move |tx| {
                let mut secrets = Self::load_in_tx(tx)?;
                let id = secrets.write_secret(key, value, label);
                Self::save_in_tx(tx, &secrets)?;
                Ok(id)
            })
            .await
    }

    async fn read_secret(
        &self,
        key: &str,
        id: Option<&str>,
    ) -> Result<Option<String>, DomainError> {
        let secrets = self.load().await?;
        Ok(secrets.read_secret(key, id))
    }

    async fn delete_secret(&self, key: &str, id: Option<&str>) -> Result<(), DomainError> {
        let key = key.to_owned();
        let id = id.map(ToOwned::to_owned);
        self.library
            .tx_async(move |tx| {
                let mut secrets = Self::load_in_tx(tx)?;
                if secrets.delete_secret(&key, id.as_deref()) {
                    Self::save_in_tx(tx, &secrets)?;
                }
                Ok(())
            })
            .await
    }

    async fn rotate_secret(&self, key: &str, id: &str) -> Result<(), DomainError> {
        let key = key.to_owned();
        let id = id.to_owned();
        self.library
            .tx_async(move |tx| {
                let mut secrets = Self::load_in_tx(tx)?;
                if secrets.rotate_secret(&key, &id) {
                    Self::save_in_tx(tx, &secrets)?;
                }
                Ok(())
            })
            .await
    }

    async fn rename_secret(&self, key: &str, id: &str, label: &str) -> Result<(), DomainError> {
        let key = key.to_owned();
        let id = id.to_owned();
        let label = label.to_owned();
        self.library
            .tx_async(move |tx| {
                let mut secrets = Self::load_in_tx(tx)?;
                if secrets.rename_secret(&key, &id, label) {
                    Self::save_in_tx(tx, &secrets)?;
                }
                Ok(())
            })
            .await
    }
}

// ============================================================================
// LlmConnectionRepository
// ============================================================================

pub struct SqliteLlmConnectionRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteLlmConnectionRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }

    fn validate_identity(
        connection: &LlmConnectionDefinition,
        expected_id: &LlmConnectionId,
    ) -> Result<(), DomainError> {
        if connection.schema_version != LLM_CONNECTION_SCHEMA_VERSION {
            return Err(DomainError::InvalidData(format!(
                "LLM connection schemaVersion {} is unsupported for {}",
                connection.schema_version,
                expected_id.as_str()
            )));
        }
        if connection.kind != LLM_CONNECTION_KIND {
            return Err(DomainError::InvalidData(format!(
                "LLM connection kind must be {} for {}",
                LLM_CONNECTION_KIND,
                expected_id.as_str()
            )));
        }
        if connection.id != *expected_id {
            return Err(DomainError::InvalidData(format!(
                "LLM connection id '{}' does not match stored key '{}'",
                connection.id.as_str(),
                expected_id.as_str()
            )));
        }
        Ok(())
    }

    fn parse_row(id_str: &str, raw_json: &str) -> Result<LlmConnectionDefinition, DomainError> {
        let expected_id = LlmConnectionId::parse(id_str).map_err(DomainError::InvalidData)?;
        let connection: LlmConnectionDefinition =
            serde_json::from_str(raw_json).map_err(|error| {
                DomainError::InvalidData(format!(
                    "Invalid LLM connection JSON for {id_str}: {error}"
                ))
            })?;
        Self::validate_identity(&connection, &expected_id)?;
        Ok(connection)
    }
}

#[async_trait]
impl LlmConnectionRepository for SqliteLlmConnectionRepository {
    async fn list_connections(&self) -> Result<Vec<LlmConnectionSummary>, DomainError> {
        self.library
            .read_async(|conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT id, raw_json FROM llm_connections ORDER BY id ASC")
                    .map_err(|e| map_sqlite_error("Prepare list llm_connections", e))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| map_sqlite_error("Query llm_connections", e))?;
                let mut result = Vec::new();
                for row in rows {
                    let (id, raw) =
                        row.map_err(|e| map_sqlite_error("Read llm_connection row", e))?;
                    result.push(Self::parse_row(&id, &raw)?.summary());
                }
                Ok(result)
            })
            .await
    }

    async fn load_connection(
        &self,
        id: &LlmConnectionId,
    ) -> Result<Option<LlmConnectionDefinition>, DomainError> {
        let id_str = id.as_str().to_owned();
        self.library
            .read_async(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM llm_connections WHERE id = ?1",
                        [&id_str],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load llm_connection", e))?;
                match raw {
                    Some(text) => Self::parse_row(&id_str, &text).map(Some),
                    None => Ok(None),
                }
            })
            .await
    }

    async fn save_connection(
        &self,
        connection: &LlmConnectionDefinition,
    ) -> Result<(), DomainError> {
        Self::validate_identity(connection, &connection.id)?;
        let id_str = connection.id.as_str().to_owned();
        let raw_json = serde_json::to_string_pretty(connection).map_err(|e| {
            DomainError::InvalidData(format!("Failed to serialize LLM connection: {e}"))
        })?;
        let now = now_epoch_ms();
        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO llm_connections (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                    params![id_str, raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Save llm_connection", e))?;
                Ok(())
            })
            .await
    }

    async fn delete_connection(&self, id: &LlmConnectionId) -> Result<(), DomainError> {
        let id_str = id.as_str().to_owned();
        self.library
            .write_async(move |conn| {
                let deleted = conn
                    .execute("DELETE FROM llm_connections WHERE id = ?1", [&id_str])
                    .map_err(|e| map_sqlite_error("Delete llm_connection", e))?;
                if deleted == 0 {
                    return Err(DomainError::NotFound(format!(
                        "LLM connection not found: {id_str}"
                    )));
                }
                Ok(())
            })
            .await
    }
}

// ============================================================================
// McpServerRepository
// ============================================================================

const MCP_REGISTRATION_SCHEMA_VERSION: u32 = 1;
const MCP_REGISTRATION_KIND: &str = "tauritavern.mcpServerRegistration";
const MCP_CATALOG_SCHEMA_VERSION: u32 = 1;
const MCP_CATALOG_KIND: &str = "tauritavern.mcpCatalogSnapshot";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredMcpRegistrationV1 {
    schema_version: u32,
    kind: String,
    id: String,
    display_name: String,
    endpoint: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    protocol_version: McpProtocolVersionPreference,
    state: McpServerState,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tool_permissions: BTreeMap<String, McpToolPermission>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tool_description_overrides: BTreeMap<String, ToolDescriptionOverride>,
}

impl StoredMcpRegistrationV1 {
    fn from_domain(registration: &McpServerRegistration) -> Self {
        Self {
            schema_version: MCP_REGISTRATION_SCHEMA_VERSION,
            kind: MCP_REGISTRATION_KIND.to_string(),
            id: registration.id().to_string(),
            display_name: registration.display_name().to_string(),
            endpoint: registration.endpoint().as_str().to_string(),
            headers: registration.request_headers().as_map().clone(),
            protocol_version: registration.protocol_version(),
            state: registration.state(),
            tool_permissions: registration.tool_permissions().clone(),
            tool_description_overrides: registration.tool_description_overrides().clone(),
        }
    }

    fn into_domain(
        self,
        expected_id: &McpRegistrationId,
    ) -> Result<McpServerRegistration, DomainError> {
        if self.schema_version != MCP_REGISTRATION_SCHEMA_VERSION {
            return Err(DomainError::InvalidData(format!(
                "mcp.registration_schema_unsupported: schemaVersion {}",
                self.schema_version
            )));
        }
        if self.kind != MCP_REGISTRATION_KIND {
            return Err(DomainError::InvalidData(format!(
                "mcp.registration_kind_invalid: kind `{}`",
                self.kind
            )));
        }
        let id = McpRegistrationId::parse(&self.id)?;
        if id != *expected_id {
            return Err(DomainError::InvalidData(format!(
                "mcp.registration_id_mismatch: id `{id}` does not match `{expected_id}`"
            )));
        }
        McpServerRegistration::try_new(
            id,
            self.display_name,
            McpEndpoint::parse(self.endpoint)?,
            self.headers,
            self.protocol_version,
            self.state,
            self.tool_permissions,
            self.tool_description_overrides,
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredMcpCatalogSnapshotV1 {
    schema_version: u32,
    kind: String,
    registration_id: String,
    endpoint: String,
    catalog: McpDiscoveryResult,
}

impl StoredMcpCatalogSnapshotV1 {
    fn from_port(
        id: &McpRegistrationId,
        endpoint: &McpEndpoint,
        snapshot: &McpDiscoveryResult,
    ) -> Self {
        Self {
            schema_version: MCP_CATALOG_SCHEMA_VERSION,
            kind: MCP_CATALOG_KIND.to_string(),
            registration_id: id.to_string(),
            endpoint: endpoint.as_str().to_string(),
            catalog: snapshot.clone(),
        }
    }

    fn into_port(
        self,
        expected_id: &McpRegistrationId,
        expected_endpoint: &McpEndpoint,
    ) -> Result<McpDiscoveryResult, DomainError> {
        if self.schema_version != MCP_CATALOG_SCHEMA_VERSION {
            return Err(DomainError::InvalidData(format!(
                "mcp.catalog_schema_unsupported: schemaVersion {}",
                self.schema_version
            )));
        }
        if self.kind != MCP_CATALOG_KIND {
            return Err(DomainError::InvalidData(format!(
                "mcp.catalog_kind_invalid: kind `{}`",
                self.kind
            )));
        }
        let id = McpRegistrationId::parse(&self.registration_id)?;
        if id != *expected_id {
            return Err(DomainError::InvalidData(format!(
                "mcp.catalog_registration_mismatch: id `{id}` does not match `{expected_id}`"
            )));
        }
        if self.endpoint != expected_endpoint.as_str() {
            return Err(DomainError::InvalidData(format!(
                "mcp.catalog_endpoint_mismatch: endpoint `{}` does not match `{}`",
                self.endpoint,
                expected_endpoint.as_str()
            )));
        }
        Ok(self.catalog)
    }
}

pub struct SqliteMcpServerRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteMcpServerRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }

    fn parse_registration(
        raw_json: &str,
        expected_id: &McpRegistrationId,
    ) -> Result<McpServerRegistration, DomainError> {
        let stored: StoredMcpRegistrationV1 = serde_json::from_str(raw_json)
            .map_err(|e| DomainError::InvalidData(format!("Invalid MCP registration JSON: {e}")))?;
        stored.into_domain(expected_id)
    }
}

#[async_trait]
impl McpServerRepository for SqliteMcpServerRepository {
    async fn scan(&self) -> Result<McpRegistrationScan, DomainError> {
        self.library
            .read_async(|conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT id, raw_json FROM mcp_servers ORDER BY id ASC")
                    .map_err(|e| map_sqlite_error("Prepare mcp_servers scan", e))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| map_sqlite_error("Query mcp_servers scan", e))?;
                let mut scan = McpRegistrationScan::default();
                for row in rows {
                    let (id_str, raw_json) =
                        row.map_err(|e| map_sqlite_error("Read mcp_servers row", e))?;
                    let file_name = format!("{id_str}.json");
                    let id = match McpRegistrationId::parse(&id_str) {
                        Ok(id) => id,
                        Err(error) => {
                            scan.issues.push(McpRegistrationStorageIssue {
                                registration_id: None,
                                file_name,
                                message: error.to_string(),
                            });
                            continue;
                        }
                    };
                    match Self::parse_registration(&raw_json, &id) {
                        Ok(registration) => scan.registrations.push(registration),
                        Err(error) => scan.issues.push(McpRegistrationStorageIssue {
                            registration_id: Some(id),
                            file_name,
                            message: error.to_string(),
                        }),
                    }
                }
                Ok(scan)
            })
            .await
    }

    async fn load(
        &self,
        id: &McpRegistrationId,
    ) -> Result<Option<McpServerRegistration>, DomainError> {
        let id = id.clone();
        self.library
            .read_async(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM mcp_servers WHERE id = ?1",
                        [id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load mcp_server", e))?;
                match raw {
                    Some(text) => Self::parse_registration(&text, &id).map(Some),
                    None => Ok(None),
                }
            })
            .await
    }

    async fn save(&self, registration: &McpServerRegistration) -> Result<(), DomainError> {
        let id_str = registration.id().to_string();
        let raw_json =
            serde_json::to_string_pretty(&StoredMcpRegistrationV1::from_domain(registration))
                .map_err(|e| {
                    DomainError::InvalidData(format!("Serialize MCP registration: {e}"))
                })?;
        let now = now_epoch_ms();
        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms)
                     VALUES (?1, ?2, NULL, ?3)
                     ON CONFLICT(id) DO UPDATE SET raw_json = excluded.raw_json, updated_at_ms = excluded.updated_at_ms",
                    params![id_str, raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Save mcp_server", e))?;
                Ok(())
            })
            .await
    }

    async fn load_catalog_snapshot(
        &self,
        id: &McpRegistrationId,
        endpoint: &McpEndpoint,
    ) -> Result<Option<McpDiscoveryResult>, DomainError> {
        let id = id.clone();
        let endpoint = endpoint.clone();
        self.library
            .read_async(move |conn| {
                let catalog_json: Option<Option<String>> = conn
                    .query_row(
                        "SELECT catalog_json FROM mcp_servers WHERE id = ?1",
                        [id.to_string()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load mcp catalog snapshot", e))?;
                let Some(Some(text)) = catalog_json else {
                    return Ok(None);
                };
                let stored: StoredMcpCatalogSnapshotV1 =
                    serde_json::from_str(&text).map_err(|e| {
                        DomainError::InvalidData(format!("Invalid MCP catalog JSON: {e}"))
                    })?;
                stored.into_port(&id, &endpoint).map(Some)
            })
            .await
    }

    async fn save_catalog_snapshot(
        &self,
        id: &McpRegistrationId,
        endpoint: &McpEndpoint,
        snapshot: &McpDiscoveryResult,
    ) -> Result<(), DomainError> {
        let id_str = id.to_string();
        let catalog_json = serde_json::to_string_pretty(&StoredMcpCatalogSnapshotV1::from_port(
            id, endpoint, snapshot,
        ))
        .map_err(|e| DomainError::InvalidData(format!("Serialize MCP catalog: {e}")))?;
        let now = now_epoch_ms();
        self.library
            .write_async(move |conn| {
                let updated = conn
                    .execute(
                        "UPDATE mcp_servers SET catalog_json = ?1, updated_at_ms = ?2 WHERE id = ?3",
                        params![catalog_json, now, id_str],
                    )
                    .map_err(|e| map_sqlite_error("Update mcp catalog snapshot", e))?;
                if updated == 0 {
                    conn.execute(
                        "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms) VALUES (?1, '{}', ?2, ?3)",
                        params![id_str, catalog_json, now],
                    )
                    .map_err(|e| map_sqlite_error("Insert mcp catalog snapshot", e))?;
                }
                Ok(())
            })
            .await
    }

    async fn remove_catalog_snapshot(&self, id: &McpRegistrationId) -> Result<(), DomainError> {
        let id_str = id.to_string();
        let now = now_epoch_ms();
        self.library
            .write_async(move |conn| {
                conn.execute(
                    "UPDATE mcp_servers SET catalog_json = NULL, updated_at_ms = ?1 WHERE id = ?2",
                    params![now, id_str],
                )
                .map_err(|e| map_sqlite_error("Remove mcp catalog snapshot", e))?;
                Ok(())
            })
            .await
    }

    async fn remove(&self, id: &McpRegistrationId) -> Result<(), DomainError> {
        let id_str = id.to_string();
        self.library
            .write_async(move |conn| {
                conn.execute("DELETE FROM mcp_servers WHERE id = ?1", [id_str])
                    .map_err(|e| map_sqlite_error("Delete mcp_server", e))?;
                Ok(())
            })
            .await
    }
}

// ============================================================================
// GroupRepository (SQL aggregation over `chats` table, zero directory scanning)
// ============================================================================

pub struct SqliteGroupRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteGroupRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }

    fn format_timestamp(timestamp: i64) -> String {
        let dt = DateTime::<Utc>::from_timestamp(timestamp / 1000, 0).unwrap_or_else(Utc::now);
        format!(
            "{}-{}-{} @{}h {}m {}s {}ms",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            dt.timestamp_subsec_millis()
        )
    }

    fn decode_group(
        id: &str,
        raw_json: &str,
        updated_at_ms: i64,
        chat_meta: &HashMap<String, (u64, i64)>,
    ) -> Result<Group, DomainError> {
        let mut value: Value = serde_json::from_str(raw_json)
            .map_err(|e| DomainError::InvalidData(format!("Invalid group JSON for {id}: {e}")))?;
        normalize_group_value_compat(&mut value, id)?;
        let mut group: Group = serde_json::from_value(value)
            .map_err(|e| DomainError::InvalidData(format!("Invalid group JSON for {id}: {e}")))?;

        group.date_added = Some(updated_at_ms);
        group.create_date = Some(Self::format_timestamp(updated_at_ms));

        let mut chat_size = 0u64;
        let mut date_last_chat = 0i64;
        let mut seen = HashSet::with_capacity(group.chats.len());
        for chat_id in &group.chats {
            if !seen.insert(chat_id.as_str()) {
                continue;
            }
            if let Some(&(size, modified_ms)) = chat_meta.get(chat_id) {
                chat_size += size;
                date_last_chat = date_last_chat.max(modified_ms);
            }
        }
        group.chat_size = Some(chat_size);
        group.date_last_chat = Some(date_last_chat);
        Ok(group)
    }

    fn query_group_chat_meta(
        conn: &rusqlite::Connection,
    ) -> Result<HashMap<String, (u64, i64)>, DomainError> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT file_name, byte_size, updated_at_ms FROM chats WHERE kind = 'group'",
            )
            .map_err(|e| map_sqlite_error("Prepare group chat metadata query", e))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?.max(0) as u64,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| map_sqlite_error("Query group chat metadata", e))?;
        let mut map = HashMap::new();
        for row in rows {
            let (name, size, modified_ms) =
                row.map_err(|e| map_sqlite_error("Read group chat metadata row", e))?;
            map.insert(name, (size, modified_ms));
        }
        Ok(map)
    }

    fn strip_derived_fields(group: &Group) -> Group {
        let mut stripped = group.clone();
        stripped.date_added = None;
        stripped.create_date = None;
        stripped.chat_size = None;
        stripped.date_last_chat = None;
        stripped
    }
}

fn normalize_group_value_compat(value: &mut Value, id: &str) -> Result<(), DomainError> {
    let object = value.as_object_mut().ok_or_else(|| {
        DomainError::InvalidData(format!("Group JSON root must be an object for '{id}'"))
    })?;

    if let Some(id_val) = object.get("id").cloned() {
        match id_val {
            Value::String(_) => {}
            Value::Number(n) if n.is_i64() || n.is_u64() => {
                object.insert("id".to_string(), Value::String(n.to_string()));
            }
            _ => {
                return Err(DomainError::InvalidData(format!(
                    "Invalid group JSON for '{id}': field 'id' must be a string or legacy integer"
                )));
            }
        }
    }

    if let Some(strategy) = object.get("activation_strategy").cloned() {
        match strategy {
            Value::Null => {
                object.insert(
                    "activation_strategy".to_string(),
                    Value::Number(Number::from(0)),
                );
            }
            Value::Bool(b) => {
                object.insert(
                    "activation_strategy".to_string(),
                    Value::Number(Number::from(if b { 1 } else { 0 })),
                );
            }
            Value::Number(n) => {
                let v = n.as_i64().ok_or_else(|| {
                    DomainError::InvalidData(format!(
                        "Invalid group JSON for '{id}': activation_strategy must be i32"
                    ))
                })?;
                i32::try_from(v).map_err(|_| {
                    DomainError::InvalidData(format!(
                        "Invalid group JSON for '{id}': activation_strategy out of i32 range"
                    ))
                })?;
            }
            _ => {
                return Err(DomainError::InvalidData(format!(
                    "Invalid group JSON for '{id}': activation_strategy invalid"
                )));
            }
        }
    }

    for field in ["date_added", "date_last_chat"] {
        if let Some(val) = object.get(field).cloned() {
            match val {
                Value::Null => {}
                Value::Number(n) if n.as_i64().is_some() => {}
                Value::Number(n) if n.as_u64().is_some() => {
                    return Err(DomainError::InvalidData(format!(
                        "Invalid group JSON for '{id}': field '{field}' outside i64 range"
                    )));
                }
                Value::Number(n) => {
                    let f = n.as_f64().ok_or_else(|| {
                        DomainError::InvalidData(format!(
                            "Invalid group JSON for '{id}': field '{field}' invalid"
                        ))
                    })?;
                    let truncated = f.trunc();
                    if !truncated.is_finite()
                        || truncated < i64::MIN as f64
                        || truncated > i64::MAX as f64
                    {
                        return Err(DomainError::InvalidData(format!(
                            "Invalid group JSON for '{id}': field '{field}' outside i64 range"
                        )));
                    }
                    object.insert(
                        field.to_string(),
                        Value::Number(Number::from(truncated as i64)),
                    );
                }
                _ => {
                    return Err(DomainError::InvalidData(format!(
                        "Invalid group JSON for '{id}': field '{field}' invalid"
                    )));
                }
            }
        }
    }
    Ok(())
}

#[async_trait]
impl GroupRepository for SqliteGroupRepository {
    async fn get_all_groups(&self) -> Result<Vec<Group>, DomainError> {
        self.library
            .read_async(|conn| {
                let chat_meta = Self::query_group_chat_meta(conn)?;
                let mut stmt = conn
                    .prepare_cached("SELECT id, raw_json, updated_at_ms FROM groups")
                    .map_err(|e| map_sqlite_error("Prepare get_all_groups", e))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    })
                    .map_err(|e| map_sqlite_error("Query get_all_groups", e))?;
                let mut groups = Vec::new();
                for row in rows {
                    let (id, raw_json, updated_at_ms) =
                        row.map_err(|e| map_sqlite_error("Read group row", e))?;
                    match Self::decode_group(&id, &raw_json, updated_at_ms, &chat_meta) {
                        Ok(group) => groups.push(group),
                        Err(error) => {
                            tracing::error!(
                                target: tt_contracts::observability::USER_VISIBLE_ERROR,
                                "Failed to decode group {id}: {error}"
                            );
                        }
                    }
                }
                Ok(groups)
            })
            .await
    }

    async fn get_group(&self, id: &str) -> Result<Option<Group>, DomainError> {
        let id = id.to_owned();
        self.library
            .read_async(move |conn| {
                let row: Option<(String, i64)> = conn
                    .query_row(
                        "SELECT raw_json, updated_at_ms FROM groups WHERE id = ?1",
                        [&id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Query get_group", e))?;
                let Some((raw_json, updated_at_ms)) = row else {
                    return Ok(None);
                };
                let chat_meta = Self::query_group_chat_meta(conn)?;
                Self::decode_group(&id, &raw_json, updated_at_ms, &chat_meta).map(Some)
            })
            .await
    }

    async fn create_group(&self, group: &Group) -> Result<Group, DomainError> {
        let stripped = Self::strip_derived_fields(group);
        let raw_json = serde_json::to_string_pretty(&stripped)
            .map_err(|e| DomainError::InternalError(format!("Failed to serialize group: {e}")))?;
        let id = group.id.clone();
        let now = now_epoch_ms();
        let mut created = group.clone();
        created.date_added = Some(now);
        created.create_date = Some(Self::format_timestamp(now));
        created.chat_size = Some(0);
        created.date_last_chat = Some(now);

        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO groups (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                    params![id, raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Create group", e))?;
                Ok(())
            })
            .await?;
        Ok(created)
    }

    async fn update_group(&self, group: &Group) -> Result<Group, DomainError> {
        let stripped = Self::strip_derived_fields(group);
        let raw_json = serde_json::to_string_pretty(&stripped)
            .map_err(|e| DomainError::InternalError(format!("Failed to serialize group: {e}")))?;
        let id = group.id.clone();
        self.library
            .tx_async(move |tx| {
                let existing: Option<i64> = tx
                    .query_row(
                        "SELECT updated_at_ms FROM groups WHERE id = ?1",
                        [&id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check group existence", e))?;
                let Some(date_added) = existing else {
                    return Err(DomainError::NotFound(format!("Group not found: {id}")));
                };
                tx.execute(
                    "UPDATE groups SET raw_json = ?1 WHERE id = ?2",
                    params![raw_json, id],
                )
                .map_err(|e| map_sqlite_error("Update group", e))?;
                let chat_meta = Self::query_group_chat_meta(tx)?;
                Self::decode_group(&id, &raw_json, date_added, &chat_meta)
            })
            .await
    }

    async fn delete_group(&self, id: &str) -> Result<(), DomainError> {
        let id = id.to_owned();
        self.library
            .tx_async(move |tx| {
                let raw_json: Option<String> = tx
                    .query_row("SELECT raw_json FROM groups WHERE id = ?1", [&id], |row| {
                        row.get(0)
                    })
                    .optional()
                    .map_err(|e| map_sqlite_error("Read group before delete", e))?;
                let Some(raw_json) = raw_json else {
                    return Err(DomainError::NotFound(format!("Group not found: {id}")));
                };
                if let Ok(mut value) = serde_json::from_str::<Value>(&raw_json)
                    && normalize_group_value_compat(&mut value, &id).is_ok()
                    && let Ok(group) = serde_json::from_value::<Group>(value)
                {
                    for chat_id in &group.chats {
                        tx.execute(
                            "DELETE FROM chats WHERE kind = 'group' AND file_name = ?1",
                            [chat_id],
                        )
                        .map_err(|e| map_sqlite_error("Cascade delete group chat", e))?;
                    }
                }
                tx.execute("DELETE FROM groups WHERE id = ?1", [&id])
                    .map_err(|e| map_sqlite_error("Delete group", e))?;
                Ok(())
            })
            .await
    }

    async fn clear_cache(&self) -> Result<(), DomainError> {
        Ok(())
    }
}

// ============================================================================
// ExtensionStoreRepository (JSON KV in SQLite, streaming Blobs on disk)
// ============================================================================

struct WriteTarget {
    namespace: String,
    table: String,
    key: String,
    blob_path: Option<PathBuf>,
    operation: WriteOperation,
}

struct MemoryByteReader {
    data: Vec<u8>,
    offset: usize,
}

#[async_trait]
impl ByteReader for MemoryByteReader {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, DomainError> {
        if self.offset >= self.data.len() || max_bytes == 0 {
            return Ok(Vec::new());
        }
        let end = (self.offset + max_bytes).min(self.data.len());
        let chunk = self.data[self.offset..end].to_vec();
        self.offset = end;
        Ok(chunk)
    }
}

struct BlobFileReader {
    file: Arc<StdMutex<std::fs::File>>,
    remaining: u64,
    path: PathBuf,
}

#[async_trait]
impl ByteReader for BlobFileReader {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, DomainError> {
        if self.remaining == 0 || max_bytes == 0 {
            return Ok(Vec::new());
        }
        let len = self.remaining.min(max_bytes as u64) as usize;
        let file = Arc::clone(&self.file);
        let path = self.path.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let mut bytes = vec![0u8; len];
            let mut guard = file.lock().unwrap();
            let mut filled = 0;
            while filled < len {
                match guard.read(&mut bytes[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(ext_io_error("read", &path, e)),
                }
            }
            bytes.truncate(filled);
            Ok(bytes)
        })
        .await
        .map_err(|e| {
            DomainError::InternalError(format!("Extension blob read task failed: {e}"))
        })??;
        if bytes.is_empty() {
            self.remaining = 0;
        } else {
            self.remaining = self.remaining.saturating_sub(bytes.len() as u64);
        }
        Ok(bytes)
    }
}

pub struct SqliteExtensionStoreRepository {
    library: Arc<SqliteLibrary>,
    blobs_base_dir: PathBuf,
    commits: CommitSessions<WriteTarget>,
}

impl SqliteExtensionStoreRepository {
    pub fn new(
        library: Arc<SqliteLibrary>,
        blobs_base_dir: PathBuf,
        staging_dir: PathBuf,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
    ) -> Self {
        Self {
            library,
            blobs_base_dir,
            commits: CommitSessions::new(staging_dir, page, max_frame_bytes),
        }
    }

    pub async fn cleanup_orphaned_commit_staging(&self) {
        self.commits.cleanup_orphans().await;
    }

    fn blob_table_dir(&self, namespace: &str, table: &str) -> Result<PathBuf, DomainError> {
        Ok(self
            .blobs_base_dir
            .join(validate_ext_component(namespace, "namespace")?)
            .join("blobs")
            .join(validate_ext_component(table, "table")?))
    }

    fn blob_path(&self, namespace: &str, table: &str, key: &str) -> Result<PathBuf, DomainError> {
        Ok(self
            .blob_table_dir(namespace, table)?
            .join(validate_ext_component(key, "key")?))
    }
}

fn validate_ext_component<'a>(raw: &'a str, label: &str) -> Result<&'a str, DomainError> {
    let value = raw.trim();
    if value.is_empty()
        || value.starts_with('.')
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    {
        return Err(DomainError::InvalidData(format!(
            "Invalid extension store {label}: use [A-Za-z0-9_.-], without a leading dot"
        )));
    }
    Ok(value)
}

fn ext_io_error(operation: &'static str, path: &Path, source: io::Error) -> DomainError {
    if source.kind() == io::ErrorKind::NotFound {
        DomainError::NotFound(format!(
            "Extension store entry {}: {source}",
            path.display()
        ))
    } else {
        DomainError::FileIo {
            operation,
            path: path.display().to_string(),
            source,
        }
    }
}

fn publish_ext_session(
    library: &SqliteLibrary,
    session: CommitSession<WriteTarget>,
) -> Result<(), DomainError> {
    let received_path = session.stage.path().to_path_buf();
    let WriteTarget {
        namespace,
        table,
        key,
        blob_path,
        operation,
    } = session.metadata;

    match operation {
        WriteOperation::SetBlob => {
            drop(session.stage);
            let target = blob_path.expect("blob write carries blob_path");
            let parent = target.parent().expect("blob path has parent");
            std::fs::create_dir_all(parent)
                .map_err(|e| ext_io_error("create directory", parent, e))?;
            replace_file_blocking(&received_path, &target)
        }
        WriteOperation::SetJson => {
            let bytes = session.stage.take_bytes_blocking()?;
            let text = String::from_utf8(bytes).map_err(|e| {
                DomainError::InvalidData(format!("Extension store JSON is not valid UTF-8: {e}"))
            })?;
            extension_store_json::validate(text.as_bytes()).map_err(|e| {
                DomainError::InvalidData(format!("Invalid extension store JSON: {e}"))
            })?;
            let now = now_epoch_ms();
            library.write_sync_kv(&namespace, &table, &key, &text, now)
        }
        WriteOperation::UpdateJson => {
            let patch_bytes = session.stage.take_bytes_blocking()?;
            extension_store_json::validate(patch_bytes.as_slice()).map_err(|e| {
                DomainError::InvalidData(format!("Invalid extension store patch JSON: {e}"))
            })?;
            let now = now_epoch_ms();
            library.with_tx(|tx| {
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT raw_json FROM extension_kv
                         WHERE namespace = ?1 AND table_name = ?2 AND entry_key = ?3",
                        params![namespace, table, key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read existing extension_kv for merge", e))?;
                let merged_bytes = extension_store_json::merge(
                    existing.as_deref().map(str::as_bytes),
                    &patch_bytes,
                )
                .map_err(|e| {
                    DomainError::InvalidData(format!("Failed to merge extension store JSON: {e}"))
                })?;
                let merged_text = String::from_utf8(merged_bytes).map_err(|e| {
                    DomainError::InvalidData(format!(
                        "Merged extension store JSON invalid UTF-8: {e}"
                    ))
                })?;
                tx.execute(
                    "INSERT OR REPLACE INTO extension_kv
                        (namespace, table_name, entry_key, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![namespace, table, key, merged_text, now],
                )
                .map_err(|e| map_sqlite_error("Persist merged extension_kv", e))?;
                Ok(())
            })
        }
    }
}

trait SqliteExtensionKvExt {
    fn write_sync_kv(
        &self,
        namespace: &str,
        table: &str,
        key: &str,
        raw_json: &str,
        now: i64,
    ) -> Result<(), DomainError>;
}

impl SqliteExtensionKvExt for SqliteLibrary {
    fn write_sync_kv(
        &self,
        namespace: &str,
        table: &str,
        key: &str,
        raw_json: &str,
        now: i64,
    ) -> Result<(), DomainError> {
        self.with_write(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO extension_kv
                    (namespace, table_name, entry_key, raw_json, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![namespace, table, key, raw_json, now],
            )
            .map_err(|e| map_sqlite_error("Persist extension_kv", e))?;
            Ok(())
        })
    }
}

#[async_trait]
impl ExtensionStoreRepository for SqliteExtensionStoreRepository {
    async fn open_entry(
        &self,
        namespace: &str,
        table: &str,
        key: &str,
        kind: EntryKind,
    ) -> Result<Option<Box<dyn ByteReader>>, DomainError> {
        let ns = validate_ext_component(namespace, "namespace")?.to_owned();
        let tbl = validate_ext_component(table, "table")?.to_owned();
        let k = validate_ext_component(key, "key")?.to_owned();
        match kind {
            EntryKind::Json => {
                let raw: Option<String> = self
                    .library
                    .read_async(move |conn| {
                        conn.query_row(
                            "SELECT raw_json FROM extension_kv
                             WHERE namespace = ?1 AND table_name = ?2 AND entry_key = ?3",
                            params![ns, tbl, k],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|e| map_sqlite_error("Open extension_kv entry", e))
                    })
                    .await?;
                Ok(raw.map(|text| {
                    Box::new(MemoryByteReader {
                        data: text.into_bytes(),
                        offset: 0,
                    }) as Box<dyn ByteReader>
                }))
            }
            EntryKind::Blob => {
                let path = self.blob_path(&ns, &tbl, &k)?;
                let opened = tokio::task::spawn_blocking(move || {
                    let file = match std::fs::File::open(&path) {
                        Ok(f) => f,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                        Err(e) => return Err(ext_io_error("open", &path, e)),
                    };
                    let remaining = file
                        .metadata()
                        .map_err(|e| ext_io_error("stat", &path, e))?
                        .len();
                    Ok(Some(BlobFileReader {
                        file: Arc::new(StdMutex::new(file)),
                        remaining,
                        path,
                    }))
                })
                .await
                .map_err(|e| DomainError::InternalError(format!("Open blob task failed: {e}")))??;
                Ok(opened.map(|r| Box::new(r) as Box<dyn ByteReader>))
            }
        }
    }

    async fn begin_commit(
        &self,
        namespace: &str,
        table: &str,
        key: &str,
        operation: WriteOperation,
    ) -> Result<CommitBegin, DomainError> {
        let ns = validate_ext_component(namespace, "namespace")?.to_owned();
        let tbl = validate_ext_component(table, "table")?.to_owned();
        let k = validate_ext_component(key, "key")?.to_owned();
        let blob_path = match operation.kind() {
            EntryKind::Blob => Some(self.blob_path(&ns, &tbl, &k)?),
            EntryKind::Json => None,
        };
        self.commits
            .begin(WriteTarget {
                namespace: ns,
                table: tbl,
                key: k,
                blob_path,
                operation,
            })
            .await
    }

    async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError> {
        self.commits.append(session_id, offset, bytes, |_| {}).await
    }

    async fn finish_commit(&self, session_id: &str, expected_size: u64) -> Result<(), DomainError> {
        let library = Arc::clone(&self.library);
        self.commits
            .finish(session_id, expected_size, |session| async move {
                tokio::task::spawn_blocking(move || publish_ext_session(&library, session))
                    .await
                    .map_err(|e| {
                        DomainError::InternalError(format!(
                            "Extension store commit task failed: {e}"
                        ))
                    })?
            })
            .await
    }

    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError> {
        self.commits.abort(session_id).await
    }

    async fn rename_json_key(
        &self,
        namespace: &str,
        table: &str,
        key: &str,
        new_key: &str,
    ) -> Result<(), DomainError> {
        let ns = validate_ext_component(namespace, "namespace")?.to_owned();
        let tbl = validate_ext_component(table, "table")?.to_owned();
        let from = validate_ext_component(key, "key")?.to_owned();
        let to = validate_ext_component(new_key, "key")?.to_owned();
        if from == to {
            return Ok(());
        }
        self.library
            .tx_async(move |tx| {
                let exists: bool = tx
                    .query_row(
                        "SELECT 1 FROM extension_kv
                         WHERE namespace = ?1 AND table_name = ?2 AND entry_key = ?3",
                        params![ns, tbl, to],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check extension_kv target", e))?
                    .is_some();
                if exists {
                    return Err(DomainError::InvalidData(format!(
                        "Extension store JSON entry already exists: {ns}:{tbl}:{to}"
                    )));
                }
                let updated = tx
                    .execute(
                        "UPDATE extension_kv SET entry_key = ?1, updated_at_ms = ?2
                         WHERE namespace = ?3 AND table_name = ?4 AND entry_key = ?5",
                        params![to, now_epoch_ms(), ns, tbl, from],
                    )
                    .map_err(|e| map_sqlite_error("Rename extension_kv entry", e))?;
                if updated == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Extension store entry not found: {ns}:{tbl}:{from}"
                    )));
                }
                Ok(())
            })
            .await
    }

    async fn delete_entry(
        &self,
        namespace: &str,
        table: &str,
        key: &str,
        kind: EntryKind,
    ) -> Result<(), DomainError> {
        let ns = validate_ext_component(namespace, "namespace")?.to_owned();
        let tbl = validate_ext_component(table, "table")?.to_owned();
        let k = validate_ext_component(key, "key")?.to_owned();
        match kind {
            EntryKind::Json => {
                self.library
                    .write_async(move |conn| {
                        let deleted = conn
                            .execute(
                                "DELETE FROM extension_kv
                                 WHERE namespace = ?1 AND table_name = ?2 AND entry_key = ?3",
                                params![ns, tbl, k],
                            )
                            .map_err(|e| map_sqlite_error("Delete extension_kv entry", e))?;
                        if deleted == 0 {
                            return Err(DomainError::NotFound(format!(
                                "Extension store entry not found: {ns}:{tbl}:{k}"
                            )));
                        }
                        Ok(())
                    })
                    .await
            }
            EntryKind::Blob => {
                let path = self.blob_path(&ns, &tbl, &k)?;
                fs::remove_file(&path)
                    .await
                    .map_err(|e| ext_io_error("delete", &path, e))
            }
        }
    }

    async fn list_keys(
        &self,
        namespace: &str,
        table: &str,
        kind: EntryKind,
    ) -> Result<Vec<String>, DomainError> {
        let ns = validate_ext_component(namespace, "namespace")?.to_owned();
        let tbl = validate_ext_component(table, "table")?.to_owned();
        match kind {
            EntryKind::Json => {
                self.library
                    .read_async(move |conn| {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT entry_key FROM extension_kv
                                 WHERE namespace = ?1 AND table_name = ?2
                                 ORDER BY entry_key ASC",
                            )
                            .map_err(|e| map_sqlite_error("Prepare list extension_kv keys", e))?;
                        let rows = stmt
                            .query_map(params![ns, tbl], |row| row.get::<_, String>(0))
                            .map_err(|e| map_sqlite_error("Query extension_kv keys", e))?;
                        rows.collect::<Result<Vec<_>, _>>()
                            .map_err(|e| map_sqlite_error("Collect extension_kv keys", e))
                    })
                    .await
            }
            EntryKind::Blob => {
                let dir = self.blob_table_dir(&ns, &tbl)?;
                list_valid_dir_names(&dir, std::fs::FileType::is_file).await
            }
        }
    }

    async fn list_tables(&self, namespace: &str) -> Result<Vec<String>, DomainError> {
        let ns = validate_ext_component(namespace, "namespace")?.to_owned();
        let ns_clone = ns.clone();
        let mut tables = self
            .library
            .read_async(move |conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT DISTINCT table_name FROM extension_kv WHERE namespace = ?1 ORDER BY table_name ASC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare list extension_kv tables", e))?;
                let rows = stmt
                    .query_map([ns_clone], |row| row.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query extension_kv tables", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect extension_kv tables", e))
            })
            .await?;
        let blobs_root = self.blobs_base_dir.join(&ns).join("blobs");
        tables.extend(list_valid_dir_names(&blobs_root, std::fs::FileType::is_dir).await?);
        tables.sort();
        tables.dedup();
        Ok(tables)
    }

    async fn delete_table(&self, namespace: &str, table: &str) -> Result<(), DomainError> {
        let ns = validate_ext_component(namespace, "namespace")?.to_owned();
        let tbl = validate_ext_component(table, "table")?.to_owned();
        let ns_clone = ns.clone();
        let tbl_clone = tbl.clone();
        let kv_deleted = self
            .library
            .write_async(move |conn| {
                conn.execute(
                    "DELETE FROM extension_kv WHERE namespace = ?1 AND table_name = ?2",
                    params![ns_clone, tbl_clone],
                )
                .map_err(|e| map_sqlite_error("Delete extension_kv table", e))
            })
            .await?;

        let blob_dir = self.blob_table_dir(&ns, &tbl)?;
        let blob_removed = match fs::remove_dir_all(&blob_dir).await {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(ext_io_error("delete table", &blob_dir, e)),
        };

        if kv_deleted == 0 && !blob_removed {
            return Err(DomainError::NotFound(format!(
                "Extension store table not found: {ns}:{tbl}"
            )));
        }
        Ok(())
    }
}

async fn list_valid_dir_names(
    directory: &Path,
    accept_type: fn(&std::fs::FileType) -> bool,
) -> Result<Vec<String>, DomainError> {
    let mut entries = match fs::read_dir(directory).await {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(ext_io_error("list directory", directory, e)),
    };
    let mut names = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| ext_io_error("list directory", directory, e))?
    {
        let ft = entry
            .file_type()
            .await
            .map_err(|e| ext_io_error("inspect entry", &entry.path(), e))?;
        if !accept_type(&ft) {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && validate_ext_component(name, "entry").is_ok_and(|norm| norm == name)
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}
