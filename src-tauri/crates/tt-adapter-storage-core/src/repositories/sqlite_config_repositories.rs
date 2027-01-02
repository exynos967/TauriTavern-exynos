use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Timelike, Utc};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use tokio::fs;

use super::{VecByteReader, validate_store_identifier};
use crate::commit_stage::{CommitSession, CommitSessions, PageGeneration};
use crate::extension_store_json;
use crate::file_system::replace_file_blocking;
use crate::sqlite::{SqliteLibrary, exec, map_sqlite_error, now_epoch_ms, query_vec};
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::extension_store::{EntryKind, ExtensionStoreNamespaceUsage, WriteOperation};
use tt_domain::errors::DomainError;
use tt_domain::models::filename::sanitize_filename;
use tt_domain::models::group::Group;
use tt_domain::models::llm_connection::{
    LLM_CONNECTION_KIND, LLM_CONNECTION_SCHEMA_VERSION, LlmConnectionDefinition, LlmConnectionId,
    LlmConnectionSecretRef, LlmConnectionSummary,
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
use tt_ports::repositories::llm_connection_repository::{
    LlmConnectionRepository, LlmConnectionSecretWrite,
};
use tt_ports::repositories::mcp_server_repository::{
    McpRegistrationScan, McpRegistrationStorageIssue, McpServerRepository,
};
use tt_ports::repositories::prompt_cache_repository::{
    PromptCacheKey, PromptCacheRepository, PromptDigestSnapshot,
};
use tt_ports::repositories::quick_reply_repository::QuickReplyRepository;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::theme_repository::ThemeRepository;

static EXTENSION_STORE_DELETE_STAGE_ID: AtomicU64 = AtomicU64::new(0);

// ============================================================================
// ThemeRepository
// ============================================================================

fn normalize_named_json_key(name: &str, invalid: &str) -> Result<String, DomainError> {
    let sanitized = sanitize_filename(&format!("{name}.json"));
    let stem = sanitized.strip_suffix(".json").unwrap_or(&sanitized);
    if stem.is_empty() {
        return Err(DomainError::InvalidData(invalid.to_owned()));
    }
    Ok(stem.to_owned())
}

pub struct SqliteThemeRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteThemeRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }

    /// Inserts a bundled default theme row into SQLite `themes` if no row with
    /// the same normalized name already exists (`INSERT OR IGNORE`), preserving
    /// any existing user edits.
    pub async fn seed_theme_if_absent_in_library(
        library: &Arc<SqliteLibrary>,
        raw_json: &str,
    ) -> Result<bool, DomainError> {
        let theme = Theme::parse(raw_json)?;
        let key = normalize_named_json_key(&theme.name, "Theme name is invalid for storage")?;
        let serialized = String::from_utf8(theme.data.to_pretty_vec())
            .map_err(|e| DomainError::InvalidData(format!("Theme JSON is not valid UTF-8: {e}")))?;
        let now = now_epoch_ms();
        let affected = library
            .tx_async(move |tx| {
                tx.execute(
                    "INSERT OR IGNORE INTO themes (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                    params![key, serialized, now],
                )
                .map_err(|e| map_sqlite_error("Seed default theme into SQLite", e))
            })
            .await?;
        Ok(affected > 0)
    }
}

#[async_trait]
impl ThemeRepository for SqliteThemeRepository {
    async fn save_theme(&self, theme: &Theme) -> Result<(), DomainError> {
        let key = normalize_named_json_key(&theme.name, "Theme name is invalid for storage")?;
        let raw_json = String::from_utf8(theme.data.to_pretty_vec())
            .map_err(|e| DomainError::InvalidData(format!("Theme JSON is not valid UTF-8: {e}")))?;
        self.library
            .upsert_raw_json_async(
                "INSERT OR REPLACE INTO themes (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                key,
                raw_json,
                "Failed to save theme",
            )
            .await
    }

    async fn delete_theme(&self, name: &str) -> Result<(), DomainError> {
        let key = normalize_named_json_key(name, "Theme name is invalid for storage")?;
        self.library
            .delete_row_async(
                "DELETE FROM themes WHERE name = ?1",
                key,
                "Failed to delete theme",
                Some(format!("Theme not found: {name}")),
            )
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

    /// Inserts a bundled default Quick Reply set into SQLite `quick_replies` if
    /// no row with the same normalized name already exists (`INSERT OR IGNORE`).
    pub async fn seed_quick_reply_if_absent_in_library(
        library: &Arc<SqliteLibrary>,
        raw_json: &str,
    ) -> Result<bool, DomainError> {
        let set = QuickReplySet::parse(raw_json)?;
        let key = normalize_named_json_key(&set.name, "Quick Reply set name is invalid")?;
        let serialized = String::from_utf8(set.data.to_pretty_vec()).map_err(|e| {
            DomainError::InvalidData(format!("Quick reply JSON is not valid UTF-8: {e}"))
        })?;
        let now = now_epoch_ms();
        let affected = library
            .tx_async(move |tx| {
                tx.execute(
                    "INSERT OR IGNORE INTO quick_replies (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                    params![key, serialized, now],
                )
                .map_err(|e| map_sqlite_error("Seed default quick reply into SQLite", e))
            })
            .await?;
        Ok(affected > 0)
    }
}

#[async_trait]
impl QuickReplyRepository for SqliteQuickReplyRepository {
    async fn save_quick_reply_set(&self, set: &QuickReplySet) -> Result<(), DomainError> {
        let key = normalize_named_json_key(&set.name, "Quick Reply set name is invalid")?;
        let raw_json = String::from_utf8(set.data.to_pretty_vec()).map_err(|e| {
            DomainError::InvalidData(format!("Quick reply JSON is not valid UTF-8: {e}"))
        })?;
        self.library
            .upsert_raw_json_async(
                "INSERT OR REPLACE INTO quick_replies (name, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                key, raw_json, "Failed to save quick reply set",
            )
            .await
    }

    async fn delete_quick_reply_set(&self, name: &str) -> Result<(), DomainError> {
        let key = normalize_named_json_key(name, "Quick Reply set name is invalid")?;
        self.library
            .delete_row_async(
                "DELETE FROM quick_replies WHERE name = ?1",
                key,
                "Failed to delete quick reply set",
                None,
            )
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
            PromptCacheKey::Claude { scope } => format!("claude-{scope}"),
            PromptCacheKey::OpenRouterClaude { scope } => format!("openrouter-claude-{scope}"),
            PromptCacheKey::ElectronHubClaude { scope } => format!("electronhub-claude-{scope}"),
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
        let raw = self
            .library
            .read_raw_json_async(
                "SELECT raw_json FROM prompt_cache WHERE cache_key = ?1",
                &cache_key,
                "Failed to load prompt cache",
            )
            .await?;
        match raw {
            Some(text) => serde_json::from_str(&text).map(Some).map_err(|e| {
                DomainError::InvalidData(format!("Invalid prompt cache JSON for {cache_key}: {e}"))
            }),
            None => Ok(None),
        }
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
        self.library
            .upsert_raw_json_async(
                "INSERT OR REPLACE INTO prompt_cache (cache_key, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                cache_key, raw_json, "Failed to save prompt cache",
            )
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

    async fn mutate_if_changed_in_tx(
        &self,
        mutate: impl FnOnce(&mut Secrets) -> bool + Send + 'static,
    ) -> Result<(), DomainError> {
        self.library
            .tx_async(move |tx| {
                let mut secrets = Self::load_in_tx(tx)?;
                if mutate(&mut secrets) {
                    Self::save_in_tx(tx, &secrets)?;
                }
                Ok(())
            })
            .await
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
        self.mutate_if_changed_in_tx(move |secrets| secrets.delete_secret(&key, id.as_deref()))
            .await
    }

    async fn rotate_secret(&self, key: &str, id: &str) -> Result<(), DomainError> {
        let key = key.to_owned();
        let id = id.to_owned();
        self.mutate_if_changed_in_tx(move |secrets| secrets.rotate_secret(&key, &id))
            .await
    }

    async fn rename_secret(&self, key: &str, id: &str, label: &str) -> Result<(), DomainError> {
        let key = key.to_owned();
        let id = id.to_owned();
        let label = label.to_owned();
        self.mutate_if_changed_in_tx(move |secrets| secrets.rename_secret(&key, &id, label))
            .await
    }
}

// ============================================================================
// LlmConnectionRepository
// ============================================================================

fn validate_envelope(
    version: u32,
    expected_version: u32,
    kind: &str,
    expected_kind: &str,
    version_error: impl FnOnce() -> String,
    kind_error: impl FnOnce() -> String,
) -> Result<(), DomainError> {
    if version != expected_version {
        return Err(DomainError::InvalidData(version_error()));
    }
    if kind != expected_kind {
        return Err(DomainError::InvalidData(kind_error()));
    }
    Ok(())
}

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
        validate_envelope(
            connection.schema_version,
            LLM_CONNECTION_SCHEMA_VERSION,
            &connection.kind,
            LLM_CONNECTION_KIND,
            || {
                format!(
                    "LLM connection schemaVersion {} is unsupported for {}",
                    connection.schema_version,
                    expected_id.as_str()
                )
            },
            || {
                format!(
                    "LLM connection kind must be {} for {}",
                    LLM_CONNECTION_KIND,
                    expected_id.as_str()
                )
            },
        )?;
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

    fn map_create_error(id_str: &str, error: rusqlite::Error) -> DomainError {
        match error {
            rusqlite::Error::SqliteFailure(err, _)
                if err.code == rusqlite::ErrorCode::ConstraintViolation
                    && matches!(
                        err.extended_code.get(),
                        rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                            | rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                            | rusqlite::ffi::SQLITE_CONSTRAINT
                    ) =>
            {
                DomainError::Conflict(format!("LLM connection `{id_str}` already exists"))
            }
            other => map_sqlite_error("Create llm_connection", other),
        }
    }
}

#[async_trait]
impl LlmConnectionRepository for SqliteLlmConnectionRepository {
    async fn list_connections(&self) -> Result<Vec<LlmConnectionSummary>, DomainError> {
        self.library
            .read_async(|conn| {
                let rows = query_vec(
                    conn,
                    "SELECT id, raw_json FROM llm_connections ORDER BY id ASC",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    [
                        "Prepare list llm_connections",
                        "Query llm_connections",
                        "Read llm_connection row",
                    ],
                )?;
                let mut result = Vec::new();
                for (id, raw) in rows {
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
        self.library
            .read_raw_json_async(
                "SELECT raw_json FROM llm_connections WHERE id = ?1",
                id.as_str(),
                "Load llm_connection",
            )
            .await?
            .map(|text| Self::parse_row(id.as_str(), &text))
            .transpose()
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
        self.library
            .upsert_raw_json_async(
                "INSERT OR REPLACE INTO llm_connections (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                id_str, raw_json, "Save llm_connection",
            )
            .await
    }

    async fn create_connection(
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
                    "INSERT INTO llm_connections (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                    params![&id_str, raw_json, now],
                )
                .map_err(|error| Self::map_create_error(&id_str, error))?;
                Ok(())
            })
            .await
    }

    async fn save_connection_with_secret(
        &self,
        connection: &LlmConnectionDefinition,
        create_only: bool,
        secret: Option<&LlmConnectionSecretWrite>,
    ) -> Result<LlmConnectionDefinition, DomainError> {
        Self::validate_identity(connection, &connection.id)?;
        let mut connection = connection.clone();
        let secret = secret.cloned();
        self.library
            .tx_async(move |tx| {
                let id_str = connection.id.as_str().to_owned();
                if create_only {
                    let exists: bool = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM llm_connections WHERE id = ?1)",
                            params![&id_str],
                            |row| row.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Check existing llm_connection", e))?;
                    if exists {
                        return Err(DomainError::Conflict(format!(
                            "LLM connection `{id_str}` already exists"
                        )));
                    }
                }

                if let Some(secret_write) = secret {
                    let mut secrets = SqliteSecretRepository::load_in_tx(tx)?;
                    let secret_id = secrets.write_secret(
                        secret_write.key.clone(),
                        secret_write.value,
                        secret_write.label.clone(),
                    );
                    SqliteSecretRepository::save_in_tx(tx, &secrets)?;
                    connection.auth.secret_ref = Some(LlmConnectionSecretRef {
                        key: secret_write.key,
                        id: secret_id,
                        label_snapshot: Some(secret_write.label),
                    });
                }

                let raw_json = serde_json::to_string_pretty(&connection).map_err(|e| {
                    DomainError::InvalidData(format!("Failed to serialize LLM connection: {e}"))
                })?;
                let now = now_epoch_ms();
                if create_only {
                    tx.execute(
                        "INSERT INTO llm_connections (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                        params![&id_str, raw_json, now],
                    )
                    .map_err(|error| Self::map_create_error(&id_str, error))?;
                } else {
                    tx.execute(
                        "INSERT OR REPLACE INTO llm_connections (id, raw_json, updated_at_ms) VALUES (?1, ?2, ?3)",
                        params![&id_str, raw_json, now],
                    )
                    .map_err(|e| map_sqlite_error("Save llm_connection", e))?;
                }

                Ok(connection)
            })
            .await
    }

    async fn delete_connection(&self, id: &LlmConnectionId) -> Result<(), DomainError> {
        let id_str = id.as_str();
        self.library
            .delete_row_async(
                "DELETE FROM llm_connections WHERE id = ?1",
                id_str.to_owned(),
                "Delete llm_connection",
                Some(format!("LLM connection not found: {id_str}")),
            )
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
        validate_envelope(
            self.schema_version,
            MCP_REGISTRATION_SCHEMA_VERSION,
            &self.kind,
            MCP_REGISTRATION_KIND,
            || {
                format!(
                    "mcp.registration_schema_unsupported: schemaVersion {}",
                    self.schema_version
                )
            },
            || format!("mcp.registration_kind_invalid: kind `{}`", self.kind),
        )?;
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
        validate_envelope(
            self.schema_version,
            MCP_CATALOG_SCHEMA_VERSION,
            &self.kind,
            MCP_CATALOG_KIND,
            || {
                format!(
                    "mcp.catalog_schema_unsupported: schemaVersion {}",
                    self.schema_version
                )
            },
            || format!("mcp.catalog_kind_invalid: kind `{}`", self.kind),
        )?;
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

    fn extract_endpoint_and_headers(raw_json: &str) -> (Option<String>, BTreeMap<String, String>) {
        let Ok(parsed) = serde_json::from_str::<Value>(raw_json) else {
            return (None, BTreeMap::new());
        };
        let Some(obj) = parsed.as_object() else {
            return (None, BTreeMap::new());
        };
        let endpoint = obj
            .get("endpoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut headers = BTreeMap::new();
        if let Some(headers_obj) = obj.get("headers").and_then(Value::as_object) {
            for (k, v) in headers_obj {
                if let Some(s) = v.as_str() {
                    headers.insert(k.clone(), s.to_owned());
                }
            }
        }
        (endpoint, headers)
    }
}

#[async_trait]
impl McpServerRepository for SqliteMcpServerRepository {
    async fn scan(&self) -> Result<McpRegistrationScan, DomainError> {
        self.library
            .read_async(|conn| {
                let rows = query_vec(
                    conn,
                    "SELECT id, raw_json FROM mcp_servers ORDER BY id ASC",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    [
                        "Prepare mcp_servers scan",
                        "Query mcp_servers scan",
                        "Read mcp_servers row",
                    ],
                )?;
                let mut scan = McpRegistrationScan::default();
                for (id_str, raw_json) in rows {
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
        self.library
            .read_raw_json_async(
                "SELECT raw_json FROM mcp_servers WHERE id = ?1",
                &id.to_string(),
                "Load mcp_server",
            )
            .await?
            .map(|text| Self::parse_registration(&text, id))
            .transpose()
    }

    async fn save(&self, registration: &McpServerRegistration) -> Result<(), DomainError> {
        let id_str = registration.id().to_string();
        let new_endpoint = registration.endpoint().as_str().trim().to_owned();
        let new_headers = registration.request_headers().as_map().clone();
        let raw_json =
            serde_json::to_string_pretty(&StoredMcpRegistrationV1::from_domain(registration))
                .map_err(|e| {
                    DomainError::InvalidData(format!("Serialize MCP registration: {e}"))
                })?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                let existing: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT raw_json, headers_updated_at_ms FROM mcp_servers WHERE id = ?1",
                        [&id_str],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read existing mcp_server for headers clock", e))?;

                let next_headers_updated_at_ms = if new_headers.is_empty() {
                    0
                } else {
                    match existing {
                        None => now,
                        Some((existing_raw, existing_headers_updated_at_ms)) => {
                            let (existing_endpoint, existing_headers) =
                                Self::extract_endpoint_and_headers(&existing_raw);
                            if existing_headers != new_headers
                                || existing_endpoint.as_deref() != Some(new_endpoint.as_str())
                                || existing_headers_updated_at_ms <= 0
                            {
                                now
                            } else {
                                existing_headers_updated_at_ms
                            }
                        }
                    }
                };

                tx.execute(
                    "INSERT INTO mcp_servers (id, raw_json, catalog_json, updated_at_ms, headers_updated_at_ms)
                     VALUES (?1, ?2, NULL, ?3, ?4)
                     ON CONFLICT(id) DO UPDATE SET
                        raw_json = excluded.raw_json,
                        updated_at_ms = excluded.updated_at_ms,
                        headers_updated_at_ms = excluded.headers_updated_at_ms",
                    params![id_str, raw_json, now, next_headers_updated_at_ms],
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
        self.library
            .delete_row_async(
                "DELETE FROM mcp_servers WHERE id = ?1",
                id.to_string(),
                "Delete mcp_server",
                None,
            )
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
                let rows = query_vec(
                    conn,
                    "SELECT id, raw_json, updated_at_ms FROM groups",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                    [
                        "Prepare get_all_groups",
                        "Query get_all_groups",
                        "Read group row",
                    ],
                )?;
                let mut groups = Vec::new();
                for (id, raw_json, updated_at_ms) in rows {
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
            .join(validate_store_identifier(
                namespace,
                "extension",
                "namespace",
            )?)
            .join("blobs")
            .join(validate_store_identifier(table, "extension", "table")?))
    }

    fn blob_path(&self, namespace: &str, table: &str, key: &str) -> Result<PathBuf, DomainError> {
        Ok(self
            .blob_table_dir(namespace, table)?
            .join(validate_store_identifier(key, "extension", "key")?))
    }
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
            library.with_write(|conn| {
                upsert_extension_kv(
                    conn,
                    &namespace,
                    &table,
                    &key,
                    &text,
                    now,
                    "Persist extension_kv",
                )
            })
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
                upsert_extension_kv(
                    tx,
                    &namespace,
                    &table,
                    &key,
                    &merged_text,
                    now,
                    "Persist merged extension_kv",
                )
            })
        }
    }
}

fn upsert_extension_kv(
    conn: &rusqlite::Connection,
    namespace: &str,
    table: &str,
    key: &str,
    raw_json: &str,
    now: i64,
    context: &str,
) -> Result<(), DomainError> {
    exec(
        conn,
        "INSERT OR REPLACE INTO extension_kv
            (namespace, table_name, entry_key, raw_json, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![namespace, table, key, raw_json, now],
        context,
    )?;
    Ok(())
}

#[async_trait]
impl ExtensionStoreRepository for SqliteExtensionStoreRepository {
    async fn list_namespaces(&self) -> Result<Vec<ExtensionStoreNamespaceUsage>, DomainError> {
        let mut usage = self
            .library
            .read_async(|conn| {
                let mut statement = conn.prepare(
                "SELECT namespace, COUNT(*), COALESCE(SUM(LENGTH(CAST(raw_json AS BLOB))), 0)
                 FROM extension_kv GROUP BY namespace",
            ).map_err(|e| map_sqlite_error("Prepare extension store namespace usage", e))?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)? as u64,
                            row.get::<_, i64>(2)? as u64,
                        ))
                    })
                    .map_err(|e| map_sqlite_error("Query extension store namespace usage", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect extension store namespace usage", e))
            })
            .await?
            .into_iter()
            .filter(|(namespace, _, _)| {
                validate_store_identifier(namespace, "extension", "namespace")
                    .is_ok_and(|normalized| normalized == namespace)
            })
            .map(|(namespace, json_entries, total_bytes)| {
                (
                    namespace.clone(),
                    ExtensionStoreNamespaceUsage {
                        namespace,
                        json_entries,
                        blob_entries: 0,
                        total_bytes,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();

        let root = self.blobs_base_dir.clone();
        let blobs = tokio::task::spawn_blocking(move || scan_extension_store_blobs(&root))
            .await
            .map_err(|e| {
                DomainError::InternalError(format!("List extension store blobs task failed: {e}"))
            })??;
        for (namespace, count, bytes) in blobs {
            let entry =
                usage
                    .entry(namespace.clone())
                    .or_insert_with(|| ExtensionStoreNamespaceUsage {
                        namespace,
                        json_entries: 0,
                        blob_entries: 0,
                        total_bytes: 0,
                    });
            entry.blob_entries = count;
            entry.total_bytes = entry.total_bytes.saturating_add(bytes);
        }
        let mut entries = usage.into_values().collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            right
                .total_bytes
                .cmp(&left.total_bytes)
                .then_with(|| left.namespace.cmp(&right.namespace))
        });
        Ok(entries)
    }

    async fn delete_namespace(&self, namespace: &str) -> Result<bool, DomainError> {
        let ns = validate_store_identifier(namespace, "extension", "namespace")?.to_owned();
        let namespace_dir = self.blobs_base_dir.join(&ns);
        let blob_dir = namespace_dir.join("blobs");
        for path in [&namespace_dir, &blob_dir] {
            match fs::symlink_metadata(path).await {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(DomainError::InvalidData(format!(
                        "Refusing to delete extension store path through symlink: {}",
                        path.display()
                    )));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(ext_io_error("inspect namespace path", path, error)),
            }
        }
        let staged_blob_dir = loop {
            let id = EXTENSION_STORE_DELETE_STAGE_ID.fetch_add(1, Ordering::Relaxed);
            let staged = namespace_dir.join(format!(".blobs-deleting-{}-{id}", std::process::id()));
            match fs::rename(&blob_dir, &staged).await {
                Ok(()) => break Some(staged),
                Err(error) if error.kind() == io::ErrorKind::NotFound => break None,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(ext_io_error(
                        "stage namespace blobs for deletion",
                        &blob_dir,
                        error,
                    ));
                }
            }
        };
        let db_ns = ns.clone();
        let kv_deleted = match self
            .library
            .write_async(move |conn| {
                conn.execute("DELETE FROM extension_kv WHERE namespace = ?1", [db_ns])
                    .map_err(|e| map_sqlite_error("Delete extension store namespace", e))
            })
            .await
        {
            Ok(deleted) => deleted,
            Err(sqlite_error) => {
                if let Some(staged) = staged_blob_dir
                    && let Err(restore_error) = fs::rename(&staged, &blob_dir).await
                {
                    return Err(DomainError::InternalError(format!(
                        "{sqlite_error}; failed to restore staged extension store blobs from {} to {}: {restore_error}",
                        staged.display(),
                        blob_dir.display()
                    )));
                }
                return Err(sqlite_error);
            }
        };
        let blob_removed = if let Some(staged) = staged_blob_dir {
            fs::remove_dir_all(&staged)
                .await
                .map_err(|error| ext_io_error("delete staged namespace blobs", &staged, error))?;
            true
        } else {
            false
        };
        match fs::remove_dir(&namespace_dir).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            Err(error) => {
                return Err(ext_io_error(
                    "remove empty namespace directory",
                    &namespace_dir,
                    error,
                ));
            }
        }
        Ok(kv_deleted > 0 || blob_removed)
    }

    async fn open_entry(
        &self,
        namespace: &str,
        table: &str,
        key: &str,
        kind: EntryKind,
    ) -> Result<Option<Box<dyn ByteReader>>, DomainError> {
        let ns = validate_store_identifier(namespace, "extension", "namespace")?.to_owned();
        let tbl = validate_store_identifier(table, "extension", "table")?.to_owned();
        let k = validate_store_identifier(key, "extension", "key")?.to_owned();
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
                    Box::new(VecByteReader::new(text.into_bytes())) as Box<dyn ByteReader>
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
        let ns = validate_store_identifier(namespace, "extension", "namespace")?.to_owned();
        let tbl = validate_store_identifier(table, "extension", "table")?.to_owned();
        let k = validate_store_identifier(key, "extension", "key")?.to_owned();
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
        let ns = validate_store_identifier(namespace, "extension", "namespace")?.to_owned();
        let tbl = validate_store_identifier(table, "extension", "table")?.to_owned();
        let from = validate_store_identifier(key, "extension", "key")?.to_owned();
        let to = validate_store_identifier(new_key, "extension", "key")?.to_owned();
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
        let ns = validate_store_identifier(namespace, "extension", "namespace")?.to_owned();
        let tbl = validate_store_identifier(table, "extension", "table")?.to_owned();
        let k = validate_store_identifier(key, "extension", "key")?.to_owned();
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
        let ns = validate_store_identifier(namespace, "extension", "namespace")?.to_owned();
        let tbl = validate_store_identifier(table, "extension", "table")?.to_owned();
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
        let ns = validate_store_identifier(namespace, "extension", "namespace")?.to_owned();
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
        let ns = validate_store_identifier(namespace, "extension", "namespace")?.to_owned();
        let tbl = validate_store_identifier(table, "extension", "table")?.to_owned();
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

fn scan_extension_store_blobs(root: &Path) -> Result<Vec<(String, u64, u64)>, DomainError> {
    let namespaces = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(ext_io_error("list namespaces", root, error)),
    };
    let mut result = Vec::new();
    for namespace_entry in namespaces {
        let namespace_entry =
            namespace_entry.map_err(|error| ext_io_error("list namespaces", root, error))?;
        let namespace = namespace_entry.file_name().to_string_lossy().into_owned();
        if !validate_store_identifier(&namespace, "extension", "namespace")
            .is_ok_and(|valid| valid == namespace)
        {
            continue;
        }
        let namespace_path = namespace_entry.path();
        let namespace_meta = match std::fs::symlink_metadata(&namespace_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(ext_io_error("stat namespace", &namespace_path, error)),
        };
        if namespace_meta.file_type().is_symlink() || !namespace_meta.file_type().is_dir() {
            continue;
        }
        let blobs_root = namespace_path.join("blobs");
        let blobs_meta = match std::fs::symlink_metadata(&blobs_root) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(ext_io_error("stat blob root", &blobs_root, error)),
        };
        if blobs_meta.file_type().is_symlink() || !blobs_meta.file_type().is_dir() {
            continue;
        }
        let tables = match std::fs::read_dir(&blobs_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(ext_io_error("list blob tables", &blobs_root, error)),
        };
        let (mut count, mut bytes) = (0_u64, 0_u64);
        for table_entry in tables {
            let table_entry = table_entry
                .map_err(|error| ext_io_error("list blob tables", &blobs_root, error))?;
            let table = table_entry.file_name().to_string_lossy().into_owned();
            if !validate_store_identifier(&table, "extension", "table")
                .is_ok_and(|valid| valid == table)
            {
                continue;
            }
            let table_path = table_entry.path();
            let table_meta = match std::fs::symlink_metadata(&table_path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(ext_io_error("stat blob table", &table_path, error)),
            };
            if table_meta.file_type().is_symlink() || !table_meta.file_type().is_dir() {
                continue;
            }
            let directory = table_path;
            for file_entry in std::fs::read_dir(&directory)
                .map_err(|error| ext_io_error("list blobs", &directory, error))?
            {
                let file_entry =
                    file_entry.map_err(|error| ext_io_error("list blobs", &directory, error))?;
                let file = file_entry.file_name().to_string_lossy().into_owned();
                if !validate_store_identifier(&file, "extension", "key")
                    .is_ok_and(|valid| valid == file)
                {
                    continue;
                }
                let file_path = file_entry.path();
                let file_meta = match std::fs::symlink_metadata(&file_path) {
                    Ok(meta) => meta,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(ext_io_error("stat blob", &file_path, error)),
                };
                if file_meta.file_type().is_symlink() || !file_meta.file_type().is_file() {
                    continue;
                }
                bytes = bytes.saturating_add(file_meta.len());
                count = count.saturating_add(1);
            }
        }
        if count > 0 {
            result.push((namespace, count, bytes));
        }
    }
    Ok(result)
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
            && validate_store_identifier(name, "extension", "entry").is_ok_and(|norm| norm == name)
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod llm_connection_tests {
    use super::*;
    use serde_json::json;
    use tt_domain::models::llm_connection::{
        LlmConnectionAdapterHints, LlmConnectionAuth, LlmConnectionCapabilities,
        LlmConnectionEndpoint, LlmConnectionProvider, LlmConnectionReverseProxy,
        LlmConnectionRouting, LlmConnectionSecretRef,
    };

    fn sample_advanced_connection(id: &str, display_name: &str) -> LlmConnectionDefinition {
        let mut source_specific = BTreeMap::new();
        source_specific.insert("vertexai_auth_mode".to_string(), json!("express"));
        source_specific.insert("vertexai_region".to_string(), json!("us-central1"));
        source_specific.insert(
            "vertexai_express_project_id".to_string(),
            json!("proj-clocktower"),
        );
        LlmConnectionDefinition {
            schema_version: LLM_CONNECTION_SCHEMA_VERSION,
            kind: LLM_CONNECTION_KIND.to_string(),
            id: LlmConnectionId::parse(id).expect("valid connection id"),
            display_name: display_name.to_string(),
            description: Some("Advanced SQLite persistence fixture".to_string()),
            provider: LlmConnectionProvider {
                chat_completion_source: "vertexai".to_string(),
                custom_api_format: None,
            },
            endpoint: LlmConnectionEndpoint {
                base_url: None,
                source_specific,
            },
            auth: LlmConnectionAuth {
                secret_ref: Some(LlmConnectionSecretRef {
                    key: "api_key_vertexai".to_string(),
                    id: "sec-vertex-01".to_string(),
                    label_snapshot: Some("Vertex Primary".to_string()),
                }),
            },
            routing: LlmConnectionRouting {
                reverse_proxy: Some(LlmConnectionReverseProxy::Url {
                    url: "https://proxy.tauritavern.local/vertex".to_string(),
                }),
            },
            adapter_hints: LlmConnectionAdapterHints {
                prompt_post_processing: Some("merge".to_string()),
                custom_include_headers: Some(r#"{"X-Route":"studio"}"#.to_string()),
                custom_include_body: Some(r#"{"seed":42}"#.to_string()),
                custom_exclude_body: Some(r#"["frequency_penalty"]"#.to_string()),
                claude_prompt_caching: Some("enabled".to_string()),
                openai_responses_mode: Some("websocket".to_string()),
            },
            capabilities: LlmConnectionCapabilities {
                streaming: Some("supported".to_string()),
                tool_calling: Some("supported".to_string()),
            },
        }
    }

    #[tokio::test]
    async fn create_connection_rejects_duplicate_id_atomically_without_modifying_existing_row() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
        let repo = SqliteLlmConnectionRepository::new(library);

        let original = sample_advanced_connection("dup-conn", "Original Display Name");
        repo.create_connection(&original)
            .await
            .expect("initial create_connection must succeed");

        let mut colliding = sample_advanced_connection("dup-conn", "Hijacked Display Name");
        colliding.description = Some("Should never overwrite".to_string());

        let err = repo
            .create_connection(&colliding)
            .await
            .expect_err("duplicate create_connection must fail");
        assert!(
            matches!(err, DomainError::Conflict(ref msg) if msg.contains("dup-conn")),
            "expected Conflict mentioning dup-conn, got: {err:?}"
        );

        let loaded = repo
            .load_connection(&original.id)
            .await
            .expect("load existing connection")
            .expect("original connection must still exist");
        assert_eq!(loaded.display_name, "Original Display Name");
        assert_eq!(
            loaded.description.as_deref(),
            Some("Advanced SQLite persistence fixture")
        );
    }

    #[tokio::test]
    async fn update_connection_display_name_preserves_advanced_fields_losslessly() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
        let repo = SqliteLlmConnectionRepository::new(library);

        let initial = sample_advanced_connection("advanced-vertex", "Vertex Initial");
        repo.create_connection(&initial)
            .await
            .expect("create advanced connection");

        let mut loaded = repo
            .load_connection(&initial.id)
            .await
            .expect("load connection")
            .expect("connection exists");
        loaded.display_name = "Vertex Renamed".to_string();
        repo.save_connection(&loaded)
            .await
            .expect("save updated connection");

        let reloaded = repo
            .load_connection(&initial.id)
            .await
            .expect("reload connection")
            .expect("connection exists after update");
        assert_eq!(reloaded.display_name, "Vertex Renamed");
        assert_eq!(
            reloaded.endpoint.source_specific.get("vertexai_auth_mode"),
            Some(&json!("express"))
        );
        assert_eq!(
            reloaded.endpoint.source_specific.get("vertexai_region"),
            Some(&json!("us-central1"))
        );
        assert_eq!(
            reloaded
                .endpoint
                .source_specific
                .get("vertexai_express_project_id"),
            Some(&json!("proj-clocktower"))
        );
        assert!(matches!(
            reloaded.routing.reverse_proxy,
            Some(LlmConnectionReverseProxy::Url { ref url })
                if url == "https://proxy.tauritavern.local/vertex"
        ));
        assert_eq!(
            reloaded.adapter_hints.prompt_post_processing.as_deref(),
            Some("merge")
        );
        assert_eq!(
            reloaded.adapter_hints.custom_include_headers.as_deref(),
            Some(r#"{"X-Route":"studio"}"#)
        );
        assert_eq!(
            reloaded.adapter_hints.custom_include_body.as_deref(),
            Some(r#"{"seed":42}"#)
        );
        assert_eq!(
            reloaded.adapter_hints.custom_exclude_body.as_deref(),
            Some(r#"["frequency_penalty"]"#)
        );
        assert_eq!(
            reloaded.adapter_hints.claude_prompt_caching.as_deref(),
            Some("enabled")
        );
        assert_eq!(
            reloaded.adapter_hints.openai_responses_mode.as_deref(),
            Some("websocket")
        );
        assert_eq!(
            reloaded.capabilities.streaming.as_deref(),
            Some("supported")
        );
        assert_eq!(
            reloaded.capabilities.tool_calling.as_deref(),
            Some("supported")
        );
        let secret_ref = reloaded
            .auth
            .secret_ref
            .expect("auth.secretRef must be preserved");
        assert_eq!(secret_ref.key, "api_key_vertexai");
        assert_eq!(secret_ref.id, "sec-vertex-01");
        assert_eq!(secret_ref.label_snapshot.as_deref(), Some("Vertex Primary"));
    }

    #[tokio::test]
    async fn save_connection_with_secret_creates_connection_and_binds_active_secret_atomically() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
        let conn_repo = SqliteLlmConnectionRepository::new(Arc::clone(&library));
        let secret_repo = SqliteSecretRepository::new(Arc::clone(&library));

        let mut conn = sample_advanced_connection("atomic-create", "Vertex Atomic");
        conn.auth.secret_ref = None;
        let secret_write = LlmConnectionSecretWrite {
            key: "api_key_vertexai".to_string(),
            value: "sk-vertex-atomic-1".to_string(),
            label: "Vertex Atomic Key".to_string(),
        };

        let saved = conn_repo
            .save_connection_with_secret(&conn, true, Some(&secret_write))
            .await
            .expect("atomic create with secret must succeed");
        let bound_ref = saved
            .auth
            .secret_ref
            .as_ref()
            .expect("returned connection must contain bound secretRef");
        assert_eq!(bound_ref.key, "api_key_vertexai");
        assert_eq!(
            bound_ref.label_snapshot.as_deref(),
            Some("Vertex Atomic Key")
        );

        let reloaded = conn_repo
            .load_connection(&conn.id)
            .await
            .expect("load saved connection")
            .expect("saved connection must exist");
        let reloaded_ref = reloaded
            .auth
            .secret_ref
            .as_ref()
            .expect("persisted connection must contain bound secretRef");
        assert_eq!(reloaded_ref.id, bound_ref.id);
        assert_eq!(reloaded_ref.key, "api_key_vertexai");
        assert_eq!(
            reloaded_ref.label_snapshot.as_deref(),
            Some("Vertex Atomic Key")
        );

        let secrets = secret_repo.load().await.expect("load secrets");
        let entries = secrets
            .secrets
            .get("api_key_vertexai")
            .expect("vertex secret slot must exist");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, bound_ref.id);
        assert_eq!(entries[0].value, "sk-vertex-atomic-1");
        assert_eq!(entries[0].label, "Vertex Atomic Key");
        assert!(entries[0].active);
    }

    #[tokio::test]
    async fn save_connection_with_secret_duplicate_create_rolls_back_without_mutating_active_secret()
     {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
        let conn_repo = SqliteLlmConnectionRepository::new(Arc::clone(&library));
        let secret_repo = SqliteSecretRepository::new(Arc::clone(&library));

        let original_secret_id = secret_repo
            .write_secret("api_key_vertexai", "sk-original-active", "Original Active")
            .await
            .expect("seed existing active secret");

        let mut existing = sample_advanced_connection("dup-atomic", "Original Connection");
        existing.auth.secret_ref = Some(LlmConnectionSecretRef {
            key: "api_key_vertexai".to_string(),
            id: original_secret_id.clone(),
            label_snapshot: Some("Original Active".to_string()),
        });
        conn_repo
            .create_connection(&existing)
            .await
            .expect("seed existing connection");

        let mut colliding = sample_advanced_connection("dup-atomic", "Conflicting Connection");
        colliding.auth.secret_ref = None;
        let colliding_secret = LlmConnectionSecretWrite {
            key: "api_key_vertexai".to_string(),
            value: "sk-colliding-must-not-persist".to_string(),
            label: "Colliding Label".to_string(),
        };

        let err = conn_repo
            .save_connection_with_secret(&colliding, true, Some(&colliding_secret))
            .await
            .expect_err("duplicate create_only with secret must fail");
        assert!(
            matches!(err, DomainError::Conflict(ref msg) if msg.contains("dup-atomic")),
            "expected Conflict mentioning dup-atomic, got: {err:?}"
        );

        let reloaded = conn_repo
            .load_connection(&existing.id)
            .await
            .expect("load existing connection")
            .expect("existing connection must remain");
        assert_eq!(reloaded.display_name, "Original Connection");
        assert_eq!(
            reloaded.auth.secret_ref.as_ref().map(|r| r.id.as_str()),
            Some(original_secret_id.as_str())
        );

        let secrets = secret_repo.load().await.expect("load secrets");
        let entries = secrets
            .secrets
            .get("api_key_vertexai")
            .expect("original secret slot must remain");
        assert_eq!(entries.len(), 1, "no new secret entry may be persisted");
        assert_eq!(entries[0].id, original_secret_id);
        assert_eq!(entries[0].value, "sk-original-active");
        assert_eq!(entries[0].label, "Original Active");
        assert!(entries[0].active, "original secret must remain active");
    }

    #[tokio::test]
    async fn save_connection_with_secret_update_atomically_binds_new_secret_and_preserves_advanced_fields()
     {
        let temp = tempfile::tempdir().expect("create temp dir");
        let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
        let conn_repo = SqliteLlmConnectionRepository::new(Arc::clone(&library));
        let secret_repo = SqliteSecretRepository::new(Arc::clone(&library));

        let initial_secret = LlmConnectionSecretWrite {
            key: "api_key_vertexai".to_string(),
            value: "sk-vertex-v1".to_string(),
            label: "Vertex v1".to_string(),
        };
        let mut initial = sample_advanced_connection("atomic-update", "Vertex v1");
        initial.auth.secret_ref = None;
        let created = conn_repo
            .save_connection_with_secret(&initial, true, Some(&initial_secret))
            .await
            .expect("create initial connection");
        let first_secret_id = created
            .auth
            .secret_ref
            .as_ref()
            .expect("initial secret ref")
            .id
            .clone();

        let mut updated = created.clone();
        updated.display_name = "Vertex v2".to_string();
        updated.auth.secret_ref = None;
        let replacement_secret = LlmConnectionSecretWrite {
            key: "api_key_vertexai".to_string(),
            value: "sk-vertex-v2".to_string(),
            label: "Vertex v2".to_string(),
        };
        let saved = conn_repo
            .save_connection_with_secret(&updated, false, Some(&replacement_secret))
            .await
            .expect("atomic update with new secret must succeed");
        let second_secret_id = saved
            .auth
            .secret_ref
            .as_ref()
            .expect("updated secret ref")
            .id
            .clone();
        assert_ne!(second_secret_id, first_secret_id);

        let reloaded = conn_repo
            .load_connection(&initial.id)
            .await
            .expect("reload updated connection")
            .expect("updated connection must exist");
        assert_eq!(reloaded.display_name, "Vertex v2");
        assert_eq!(
            reloaded.auth.secret_ref.as_ref().map(|r| (
                r.key.as_str(),
                r.id.as_str(),
                r.label_snapshot.as_deref()
            )),
            Some((
                "api_key_vertexai",
                second_secret_id.as_str(),
                Some("Vertex v2")
            ))
        );
        assert_eq!(
            reloaded.endpoint.source_specific.get("vertexai_region"),
            Some(&json!("us-central1"))
        );
        assert!(matches!(
            reloaded.routing.reverse_proxy,
            Some(LlmConnectionReverseProxy::Url { ref url })
                if url == "https://proxy.tauritavern.local/vertex"
        ));
        assert_eq!(
            reloaded.adapter_hints.custom_include_headers.as_deref(),
            Some(r#"{"X-Route":"studio"}"#)
        );
        assert_eq!(
            reloaded.capabilities.tool_calling.as_deref(),
            Some("supported")
        );

        let secrets = secret_repo.load().await.expect("load secrets");
        let entries = secrets
            .secrets
            .get("api_key_vertexai")
            .expect("vertex secret slot");
        assert_eq!(entries.len(), 2);
        let first = entries
            .iter()
            .find(|e| e.id == first_secret_id)
            .expect("first secret retained");
        let second = entries
            .iter()
            .find(|e| e.id == second_secret_id)
            .expect("second secret stored");
        assert!(!first.active);
        assert!(second.active);
        assert_eq!(second.value, "sk-vertex-v2");
        assert_eq!(second.label, "Vertex v2");
    }
}

#[cfg(test)]
mod config_repo_tests {
    use super::*;
    use serde_json::json;

    async fn write_ext_entry(
        repo: &SqliteExtensionStoreRepository,
        ns: &str,
        table: &str,
        key: &str,
        op: WriteOperation,
        payload: &[u8],
    ) {
        let begin = repo.begin_commit(ns, table, key, op).await.unwrap();
        repo.append_commit(&begin.session_id, 0, payload)
            .await
            .unwrap();
        repo.finish_commit(&begin.session_id, payload.len() as u64)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn extension_store_blob_streaming_rename_delete_list_and_delete_table() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let blobs_base = temp.path().join("_tauritavern/extension-store");
        let repo = SqliteExtensionStoreRepository::new(
            Arc::clone(&library),
            blobs_base.clone(),
            temp.path().join("_tauritavern/.staging/ext"),
            Arc::default(),
            1024 * 1024,
        );

        // 1. Blob multi-chunk streaming via BlobFileReader::read_chunk to EOF.
        let blob_bytes: Vec<u8> = (0u8..120).collect();
        write_ext_entry(
            &repo,
            "ns1",
            "shared_tbl",
            "bin1",
            WriteOperation::SetBlob,
            &blob_bytes,
        )
        .await;
        assert!(
            repo.open_entry("ns1", "shared_tbl", "missing", EntryKind::Blob)
                .await
                .unwrap()
                .is_none()
        );
        let mut reader = repo
            .open_entry("ns1", "shared_tbl", "bin1", EntryKind::Blob)
            .await
            .unwrap()
            .expect("blob entry exists");
        assert!(reader.read_chunk(0).await.unwrap().is_empty());
        let mut streamed = Vec::new();
        let mut chunk_count = 0usize;
        loop {
            let chunk = reader.read_chunk(29).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            assert!(chunk.len() <= 29);
            streamed.extend_from_slice(&chunk);
            chunk_count += 1;
        }
        assert!(chunk_count >= 4, "expected multi-chunk streaming");
        assert_eq!(streamed, blob_bytes);
        // Subsequent reads after EOF continue returning empty cleanly.
        assert!(reader.read_chunk(16).await.unwrap().is_empty());

        // 2. rename_json_key: happy path, conflict, missing source, same-name no-op.
        write_ext_entry(
            &repo,
            "ns1",
            "shared_tbl",
            "k_src",
            WriteOperation::SetJson,
            br#"{"v":"src"}"#,
        )
        .await;
        write_ext_entry(
            &repo,
            "ns1",
            "shared_tbl",
            "k_taken",
            WriteOperation::SetJson,
            br#"{"v":"taken"}"#,
        )
        .await;

        let conflict = repo
            .rename_json_key("ns1", "shared_tbl", "k_src", "k_taken")
            .await
            .expect_err("renaming onto existing target must fail");
        assert!(matches!(conflict, DomainError::InvalidData(_)));

        let missing = repo
            .rename_json_key("ns1", "shared_tbl", "k_missing", "k_new")
            .await
            .expect_err("renaming missing source must return NotFound");
        assert!(matches!(missing, DomainError::NotFound(_)));

        repo.rename_json_key("ns1", "shared_tbl", "k_src", "k_src")
            .await
            .expect("same-name rename is a no-op");

        repo.rename_json_key("ns1", "shared_tbl", "k_src", "k_moved")
            .await
            .expect("rename to free key succeeds");
        assert!(
            repo.open_entry("ns1", "shared_tbl", "k_src", EntryKind::Json)
                .await
                .unwrap()
                .is_none()
        );
        let moved_bytes = repo
            .open_entry("ns1", "shared_tbl", "k_moved", EntryKind::Json)
            .await
            .unwrap()
            .unwrap()
            .read_chunk(128)
            .await
            .unwrap();
        assert_eq!(moved_bytes, br#"{"v":"src"}"#);

        // 3. list_keys & list_tables merge + deduplicate KV and Blob tables.
        write_ext_entry(&repo, "ns1", "kv_only", "a", WriteOperation::SetJson, b"1").await;
        write_ext_entry(
            &repo,
            "ns1",
            "blob_only",
            "b2",
            WriteOperation::SetBlob,
            b"xyz",
        )
        .await;
        write_ext_entry(
            &repo,
            "ns1",
            "shared_tbl",
            "bin0",
            WriteOperation::SetBlob,
            b"00",
        )
        .await;

        assert_eq!(
            repo.list_keys("ns1", "shared_tbl", EntryKind::Json)
                .await
                .unwrap(),
            vec!["k_moved", "k_taken"]
        );
        assert_eq!(
            repo.list_keys("ns1", "shared_tbl", EntryKind::Blob)
                .await
                .unwrap(),
            vec!["bin0", "bin1"]
        );
        assert_eq!(
            repo.list_tables("ns1").await.unwrap(),
            vec!["blob_only", "kv_only", "shared_tbl"]
        );

        // 4. delete_entry removes individual Json/Blob entries and errors on missing.
        repo.delete_entry("ns1", "shared_tbl", "k_taken", EntryKind::Json)
            .await
            .unwrap();
        assert!(matches!(
            repo.delete_entry("ns1", "shared_tbl", "k_taken", EntryKind::Json)
                .await,
            Err(DomainError::NotFound(_))
        ));
        repo.delete_entry("ns1", "shared_tbl", "bin0", EntryKind::Blob)
            .await
            .unwrap();
        assert!(matches!(
            repo.delete_entry("ns1", "shared_tbl", "bin0", EntryKind::Blob)
                .await,
            Err(DomainError::NotFound(_))
        ));

        // 5. delete_table returns NotFound when absent and deletes both KV and Blob when present.
        assert!(matches!(
            repo.delete_table("ns1", "absent_tbl").await,
            Err(DomainError::NotFound(_))
        ));
        repo.delete_table("ns1", "shared_tbl").await.unwrap();
        assert!(
            repo.list_keys("ns1", "shared_tbl", EntryKind::Json)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            repo.list_keys("ns1", "shared_tbl", EntryKind::Blob)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!blobs_base.join("ns1/blobs/shared_tbl").exists());
        assert_eq!(
            repo.list_tables("ns1").await.unwrap(),
            vec!["blob_only", "kv_only"]
        );
    }

    #[tokio::test]
    async fn group_repo_compat_normalization_update_preserves_date_added_and_isolates_corrupt_rows()
    {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteGroupRepository::new(Arc::clone(&library));

        // Direct compat normalization checks: valid legacy forms.
        let mut legacy = json!({
            "id": 9001,
            "name": "Legacy",
            "activation_strategy": true,
            "date_added": 1700000000123.75,
            "date_last_chat": 1700000000999.25
        });
        normalize_group_value_compat(&mut legacy, "9001").expect("valid compat payload");
        assert_eq!(legacy["id"], json!("9001"));
        assert_eq!(legacy["activation_strategy"], json!(1));
        assert_eq!(legacy["date_added"], json!(1_700_000_000_123i64));
        assert_eq!(legacy["date_last_chat"], json!(1_700_000_000_999i64));

        let mut null_strategy = json!({
            "id": "g-null",
            "name": "NullStrategy",
            "activation_strategy": null
        });
        normalize_group_value_compat(&mut null_strategy, "g-null").expect("null strategy -> 0");
        assert_eq!(null_strategy["activation_strategy"], json!(0));

        // Rejection checks: out-of-range activation_strategy, overflow timestamps, invalid types.
        for bad in [
            json!("not-an-object"),
            json!({"id": 1.5, "name": "BadId"}),
            json!({"id": "g", "name": "BadStratHi", "activation_strategy": (i32::MAX as i64) + 1}),
            json!({"id": "g", "name": "BadStratLo", "activation_strategy": (i32::MIN as i64) - 1}),
            json!({"id": "g", "name": "BadStratFloat", "activation_strategy": 1.5}),
            json!({"id": "g", "name": "OverflowU64", "date_added": u64::MAX}),
            json!({"id": "g", "name": "OverflowPosFloat", "date_added": 1.0e20}),
            json!({"id": "g", "name": "OverflowNegFloat", "date_last_chat": -1.0e20}),
            json!({"id": "g", "name": "BadDateType", "date_added": "NaN"}),
        ] {
            let mut val = bad.clone();
            assert!(
                matches!(
                    normalize_group_value_compat(&mut val, "bad"),
                    Err(DomainError::InvalidData(_))
                ),
                "expected InvalidData for {bad}"
            );
        }

        // Seed chats and groups (including duplicate chat_id, corrupt JSON, and raw NaN row).
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO chats (kind, owner_key, file_name, header_raw, byte_size, created_at_ms, updated_at_ms)
                     VALUES
                        ('group', '', 'gc1', '{}', 400, 1000, 3000),
                        ('group', '', 'gc2', '{}', 250, 1000, 5000)",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed group chats", e))?;
                tx.execute(
                    "INSERT INTO groups (id, raw_json, updated_at_ms) VALUES
                        ('valid-dup', '{\"id\":123,\"name\":\"Party\",\"chats\":[\"gc1\",\"gc1\",\"gc2\"]}', 111111),
                        ('corrupt-json', '{broken', 222222),
                        ('corrupt-nan', '{\"id\":\"corrupt-nan\",\"name\":\"Bad\",\"date_added\":NaN}', 333333)",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed groups", e))?;
                Ok(())
            })
            .unwrap();

        // Raw NaN JSON fails on direct get_group.
        assert!(matches!(
            repo.get_group("corrupt-nan").await,
            Err(DomainError::InvalidData(_))
        ));

        // get_all_groups isolates corrupt rows and deduplicates repeated chat_id when summing chat_size.
        let all = repo.get_all_groups().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "123");
        assert_eq!(all[0].chat_size, Some(650)); // 400 + 250, NOT 400 + 400 + 250
        assert_eq!(all[0].date_last_chat, Some(5000));
        assert_eq!(all[0].date_added, Some(111111));

        // update_group preserves original date_added and rejects missing group.
        let mut updated = all[0].clone();
        updated.id = "valid-dup".to_string();
        updated.name = "Renamed Party".to_string();
        let saved = repo.update_group(&updated).await.unwrap();
        assert_eq!(saved.name, "Renamed Party");
        assert_eq!(saved.date_added, Some(111111));

        let mut missing_group = updated;
        missing_group.id = "does-not-exist".to_string();
        assert!(matches!(
            repo.update_group(&missing_group).await,
            Err(DomainError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn mcp_repo_validates_catalog_envelope_and_removes_catalog_preserving_registration() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteMcpServerRepository::new(Arc::clone(&library));

        let reg = McpServerRegistration::new_paused(
            "Local Tools",
            McpEndpoint::parse("https://mcp.example.com/rpc").unwrap(),
            BTreeMap::new(),
            McpProtocolVersionPreference::Auto,
        )
        .unwrap();
        let other_id = McpRegistrationId::generate();
        let other_endpoint = McpEndpoint::parse("https://other.example.com/rpc").unwrap();
        repo.save(&reg).await.unwrap();

        let discovery = McpDiscoveryResult {
            protocol_version: "2025-11-25".to_string(),
            server_name: Some("Demo".to_string()),
            server_version: Some("1.0".to_string()),
            tools: Vec::new(),
            diagnostics: Vec::new(),
        };
        repo.save_catalog_snapshot(reg.id(), reg.endpoint(), &discovery)
            .await
            .unwrap();
        assert_eq!(
            repo.load_catalog_snapshot(reg.id(), reg.endpoint())
                .await
                .unwrap(),
            Some(discovery.clone())
        );

        // StoredMcpCatalogSnapshotV1::into_port rejects mismatched schemaVersion, kind,
        // registration_id, and endpoint.
        let base_stored =
            StoredMcpCatalogSnapshotV1::from_port(reg.id(), reg.endpoint(), &discovery);
        let mut bad_version = serde_json::to_value(&base_stored).unwrap();
        bad_version["schemaVersion"] = json!(99);
        let mut bad_kind = serde_json::to_value(&base_stored).unwrap();
        bad_kind["kind"] = json!("tauritavern.wrongKind");
        let mut bad_reg = serde_json::to_value(&base_stored).unwrap();
        bad_reg["registrationId"] = json!(other_id.to_string());
        let mut bad_ep = serde_json::to_value(&base_stored).unwrap();
        bad_ep["endpoint"] = json!(other_endpoint.as_str());

        for (label, raw_val, expected_fragment) in [
            ("schemaVersion", bad_version, "catalog_schema_unsupported"),
            ("kind", bad_kind, "catalog_kind_invalid"),
            ("registrationId", bad_reg, "catalog_registration_mismatch"),
            ("endpoint", bad_ep, "catalog_endpoint_mismatch"),
        ] {
            let serialized = serde_json::to_string(&raw_val).unwrap();
            let reg_id_str = reg.id().to_string();
            library
                .with_write(|conn| {
                    conn.execute(
                        "UPDATE mcp_servers SET catalog_json = ?1 WHERE id = ?2",
                        params![serialized, reg_id_str],
                    )
                    .map_err(|e| map_sqlite_error("inject invalid catalog", e))?;
                    Ok(())
                })
                .unwrap();
            let err = repo
                .load_catalog_snapshot(reg.id(), reg.endpoint())
                .await
                .expect_err("mismatched catalog envelope must fail");
            assert!(
                matches!(err, DomainError::InvalidData(ref m) if m.contains(expected_fragment)),
                "{label}: expected InvalidData containing {expected_fragment}, got {err:?}"
            );
        }

        // remove_catalog_snapshot clears catalog while preserving registration.
        repo.save_catalog_snapshot(reg.id(), reg.endpoint(), &discovery)
            .await
            .unwrap();
        repo.remove_catalog_snapshot(reg.id()).await.unwrap();
        assert_eq!(
            repo.load_catalog_snapshot(reg.id(), reg.endpoint())
                .await
                .unwrap(),
            None
        );
        let preserved = repo
            .load(reg.id())
            .await
            .unwrap()
            .expect("registration must survive remove_catalog_snapshot");
        assert_eq!(preserved.display_name(), "Local Tools");
        assert_eq!(preserved.endpoint(), reg.endpoint());
    }

    #[tokio::test]
    async fn secret_repo_migrates_legacy_flat_strings_and_only_persists_when_changed() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteSecretRepository::new(Arc::clone(&library));

        // Seed legacy flat string JSON in SQLite `secrets`.
        library
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO secrets (id, raw_json, updated_at_ms)
                     VALUES (1, '{\"api_key_openai\":\"sk-legacy-1\",\"_migrated\":true,\"blank\":\"   \"}', 1000)",
                    [],
                )
                .map_err(|e| map_sqlite_error("seed legacy secrets", e))?;
                Ok(())
            })
            .unwrap();

        let loaded = repo.load().await.unwrap();
        let entries = loaded
            .secrets
            .get("api_key_openai")
            .expect("legacy string migrated to SecretEntry list");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].value, "sk-legacy-1");
        assert_eq!(entries[0].label, "api_key_openai");
        assert!(entries[0].active);
        assert!(!loaded.secrets.contains_key("_migrated"));
        assert!(!loaded.secrets.contains_key("blank"));
        let first_id = entries[0].id.clone();

        // Migration must have persisted the new array format back into SQLite.
        let (persisted_raw, migrated_ts): (String, i64) = library
            .with_read(|conn| {
                conn.query_row(
                    "SELECT raw_json, updated_at_ms FROM secrets WHERE id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| map_sqlite_error("read persisted secrets", e))
            })
            .unwrap();
        let persisted_val: Value = serde_json::from_str(&persisted_raw).unwrap();
        assert!(persisted_val["api_key_openai"].is_array());
        assert!(migrated_ts > 1000);

        // Add a second secret so rotate/rename/delete can be tested on real and missing IDs.
        let second_id = repo
            .write_secret("api_key_openai", "sk-second-2", "Second")
            .await
            .unwrap();

        let set_sentinel_ts = || {
            library
                .with_write(|conn| {
                    conn.execute("UPDATE secrets SET updated_at_ms = 4242 WHERE id = 1", [])
                        .map_err(|e| map_sqlite_error("set sentinel ts", e))?;
                    Ok(())
                })
                .unwrap();
        };
        let read_ts = || -> i64 {
            library
                .with_read(|conn| {
                    conn.query_row("SELECT updated_at_ms FROM secrets WHERE id = 1", [], |r| {
                        r.get(0)
                    })
                    .map_err(|e| map_sqlite_error("read ts", e))
                })
                .unwrap()
        };

        // No-op rotate / rename / delete MUST NOT persist (sentinel updated_at_ms stays 4242).
        set_sentinel_ts();
        repo.rotate_secret("api_key_openai", "nonexistent-id")
            .await
            .unwrap();
        assert_eq!(read_ts(), 4242);

        repo.rename_secret("api_key_openai", "nonexistent-id", "Ignored")
            .await
            .unwrap();
        assert_eq!(read_ts(), 4242);

        repo.delete_secret("api_key_openai", Some("nonexistent-id"))
            .await
            .unwrap();
        assert_eq!(read_ts(), 4242);

        // Actual changes DO persist (updated_at_ms advances past 4242).
        set_sentinel_ts();
        repo.rotate_secret("api_key_openai", &first_id)
            .await
            .unwrap();
        assert!(read_ts() > 4242);
        assert_eq!(
            repo.read_secret("api_key_openai", None)
                .await
                .unwrap()
                .as_deref(),
            Some("sk-legacy-1")
        );

        set_sentinel_ts();
        repo.rename_secret("api_key_openai", &first_id, "Renamed Key")
            .await
            .unwrap();
        assert!(read_ts() > 4242);
        assert_eq!(
            repo.load().await.unwrap().secrets["api_key_openai"]
                .iter()
                .find(|e| e.id == first_id)
                .unwrap()
                .label,
            "Renamed Key"
        );

        set_sentinel_ts();
        repo.delete_secret("api_key_openai", Some(&second_id))
            .await
            .unwrap();
        assert!(read_ts() > 4242);
        assert_eq!(
            repo.load().await.unwrap().secrets["api_key_openai"].len(),
            1
        );
    }
}
