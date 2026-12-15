use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error, now_epoch_ms};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::profile::{
    AGENT_PROFILE_KIND, AGENT_PROFILE_SCHEMA_VERSION, AgentProfileDefinition, AgentProfileId,
    AgentProfileSummary, deserialize_profile_definition,
};
use tt_ports::repositories::agent_profile_repository::{
    AgentProfileRepository, AgentProfileStorageIssue, AgentProfileStorageIssueKind,
    AgentProfileStorageRepairAction, AgentProfileStorageScan,
};

pub struct SqliteAgentProfileRepository {
    library: Arc<SqliteLibrary>,
}

impl SqliteAgentProfileRepository {
    pub fn new(library: Arc<SqliteLibrary>) -> Self {
        Self { library }
    }
}

#[async_trait]
impl AgentProfileRepository for SqliteAgentProfileRepository {
    async fn load_profile(
        &self,
        id: &AgentProfileId,
    ) -> Result<Option<AgentProfileDefinition>, DomainError> {
        let id_owned = id.clone();
        self.library
            .read_async(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM agent_profiles WHERE id = ?1",
                        [id_owned.as_str()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load agent_profile", e))?;
                let Some(raw) = raw else {
                    return Ok(None);
                };
                let value: Value = serde_json::from_str(&raw).map_err(|error| {
                    DomainError::InvalidData(format!(
                        "Invalid Agent profile JSON for {}: {error}",
                        id_owned.as_str()
                    ))
                })?;
                Ok(Some(profile_from_value(value, &id_owned)?))
            })
            .await
    }

    async fn save_profile(&self, profile: &AgentProfileDefinition) -> Result<(), DomainError> {
        validate_profile_identity(profile, &profile.id)?;
        let id = profile.id.as_str().to_owned();
        let raw_json = serde_json::to_string_pretty(profile).map_err(|error| {
            DomainError::InvalidData(format!("Failed to serialize Agent profile: {error}"))
        })?;
        let now = now_epoch_ms();
        self.library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO agent_profiles (id, raw_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)",
                    params![id, raw_json, now],
                )
                .map_err(|e| map_sqlite_error("Save agent_profile", e))?;
                Ok(())
            })
            .await
    }

    async fn delete_profile(&self, id: &AgentProfileId) -> Result<(), DomainError> {
        let id_str = id.as_str().to_owned();
        self.library
            .write_async(move |conn| {
                let deleted = conn
                    .execute("DELETE FROM agent_profiles WHERE id = ?1", [&id_str])
                    .map_err(|e| map_sqlite_error("Delete agent_profile", e))?;
                if deleted == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Agent profile not found: {id_str}"
                    )));
                }
                Ok(())
            })
            .await
    }

    async fn scan_profiles(&self) -> Result<AgentProfileStorageScan, DomainError> {
        self.library
            .read_async(|conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT id, raw_json FROM agent_profiles ORDER BY id ASC")
                    .map_err(|e| map_sqlite_error("Prepare scan agent_profiles", e))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| map_sqlite_error("Query scan agent_profiles", e))?;

                let mut scan = AgentProfileStorageScan {
                    profiles: Vec::new(),
                    issues: Vec::new(),
                };
                for row in rows {
                    let (raw_id, content) =
                        row.map_err(|e| map_sqlite_error("Read agent_profile row", e))?;
                    let file_id =
                        AgentProfileId::parse(&raw_id).map_err(DomainError::InvalidData)?;
                    let file_name = format!("{}.json", file_id.as_str());
                    match scan_profile_content(&file_id, file_name, &content) {
                        ProfileScanOutcome::Profile(summary) => scan.profiles.push(summary),
                        ProfileScanOutcome::Issue(issue) => scan.issues.push(issue),
                    }
                }
                Ok(scan)
            })
            .await
    }

    async fn normalize_profile_file_identity(
        &self,
        id: &AgentProfileId,
    ) -> Result<(), DomainError> {
        let id_owned = id.clone();
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                let content: Option<String> = tx
                    .query_row(
                        "SELECT raw_json FROM agent_profiles WHERE id = ?1",
                        [id_owned.as_str()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load agent_profile for identity repair", e))?;
                let Some(content) = content else {
                    return Err(DomainError::NotFound(format!(
                        "Agent profile not found: {}",
                        id_owned.as_str()
                    )));
                };
                let mut value: Value = serde_json::from_str(&content).map_err(|error| {
                    DomainError::InvalidData(format!(
                        "Agent profile file {}.json is not valid JSON and cannot be identity-repaired: {error}",
                        id_owned.as_str()
                    ))
                })?;
                let changed = normalize_profile_identity_value(&mut value, &id_owned)?;
                profile_from_value(value.clone(), &id_owned).map_err(|error| {
                    DomainError::InvalidData(format!(
                        "Agent profile file {}.json cannot be repaired without replacing profile content: {error}",
                        id_owned.as_str()
                    ))
                })?;
                if !changed {
                    return Ok(());
                }
                let updated = serde_json::to_string_pretty(&value).map_err(|error| {
                    DomainError::InvalidData(format!(
                        "Failed to serialize Agent profile repair: {error}"
                    ))
                })?;
                tx.execute(
                    "UPDATE agent_profiles SET raw_json = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![updated, now, id_owned.as_str()],
                )
                .map_err(|e| map_sqlite_error("Update repaired agent_profile", e))?;
                Ok(())
            })
            .await
    }
}

enum ProfileScanOutcome {
    Profile(AgentProfileSummary),
    Issue(AgentProfileStorageIssue),
}

fn scan_profile_content(
    file_id: &AgentProfileId,
    file_name: String,
    content: &str,
) -> ProfileScanOutcome {
    let value = match serde_json::from_str::<Value>(content) {
        Ok(value) => value,
        Err(error) => {
            return ProfileScanOutcome::Issue(profile_issue(
                file_id.clone(),
                file_name,
                AgentProfileStorageIssueKind::InvalidJson,
                format!(
                    "Invalid Agent profile JSON in {}: {error}",
                    file_id.as_str()
                ),
            ));
        }
    };
    match profile_from_value(value.clone(), file_id) {
        Ok(profile) => ProfileScanOutcome::Profile(profile.summary()),
        Err(original_error) => {
            let mut normalized = value;
            let normalized_result = normalize_profile_identity_value(&mut normalized, file_id)
                .and_then(|_| profile_from_value(normalized, file_id));
            if normalized_result.is_ok() {
                return ProfileScanOutcome::Issue(profile_issue(
                    file_id.clone(),
                    file_name,
                    AgentProfileStorageIssueKind::InvalidFileIdentity,
                    original_error.to_string(),
                ));
            }
            ProfileScanOutcome::Issue(profile_issue(
                file_id.clone(),
                file_name,
                AgentProfileStorageIssueKind::InvalidProfile,
                original_error.to_string(),
            ))
        }
    }
}

fn profile_issue(
    profile_id: AgentProfileId,
    file_name: String,
    kind: AgentProfileStorageIssueKind,
    message: String,
) -> AgentProfileStorageIssue {
    let recommended_action = match kind {
        AgentProfileStorageIssueKind::InvalidJson => Some(AgentProfileStorageRepairAction::Delete),
        AgentProfileStorageIssueKind::InvalidFileIdentity => {
            Some(AgentProfileStorageRepairAction::NormalizeIdentity)
        }
        AgentProfileStorageIssueKind::InvalidProfile => None,
    };
    AgentProfileStorageIssue {
        profile_id,
        file_name,
        kind,
        recommended_action,
        message,
    }
}

fn normalize_profile_identity_value(
    value: &mut Value,
    id: &AgentProfileId,
) -> Result<bool, DomainError> {
    let object = value.as_object_mut().ok_or_else(|| {
        DomainError::InvalidData("Agent profile file must contain a JSON object".to_string())
    })?;

    let mut changed = false;
    if !object
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .is_some_and(|version| {
            u32::try_from(version)
                .ok()
                .is_some_and(is_supported_profile_schema_version)
        })
    {
        object.insert(
            "schemaVersion".to_string(),
            Value::from(AGENT_PROFILE_SCHEMA_VERSION),
        );
        changed = true;
    }
    if object.get("kind").and_then(Value::as_str) != Some(AGENT_PROFILE_KIND) {
        object.insert("kind".to_string(), Value::from(AGENT_PROFILE_KIND));
        changed = true;
    }
    if object.get("id").and_then(Value::as_str) != Some(id.as_str()) {
        object.insert("id".to_string(), Value::from(id.as_str()));
        changed = true;
    }
    Ok(changed)
}

fn profile_from_value(
    value: Value,
    file_id: &AgentProfileId,
) -> Result<AgentProfileDefinition, DomainError> {
    let profile = deserialize_profile_definition(value).map_err(|error| {
        DomainError::InvalidData(format!(
            "Invalid Agent profile {}: {error}",
            file_id.as_str()
        ))
    })?;
    validate_profile_identity(&profile, file_id)?;
    Ok(profile)
}

fn validate_profile_identity(
    profile: &AgentProfileDefinition,
    file_id: &AgentProfileId,
) -> Result<(), DomainError> {
    if !is_supported_profile_schema_version(profile.schema_version) {
        return Err(DomainError::InvalidData(format!(
            "Unsupported Agent profile schemaVersion {} in {}",
            profile.schema_version,
            file_id.as_str()
        )));
    }
    if profile.kind != AGENT_PROFILE_KIND {
        return Err(DomainError::InvalidData(format!(
            "Invalid Agent profile kind `{}` in {}",
            profile.kind,
            file_id.as_str()
        )));
    }
    if profile.id != *file_id {
        return Err(DomainError::InvalidData(format!(
            "Agent profile id `{}` does not match file name `{}`",
            profile.id.as_str(),
            file_id.as_str()
        )));
    }
    Ok(())
}

fn is_supported_profile_schema_version(version: u32) -> bool {
    matches!(version, 1..=AGENT_PROFILE_SCHEMA_VERSION)
}
