use std::sync::Arc;

use serde_json::{Map, Value};
use tt_domain::models::preset::PresetType;
use tt_domain::models::script::{
    ScriptButton, ScriptKey, ScriptRecord, ScriptScopeKind, export_scripts_to_tavern_helper_value,
    extract_scripts_from_extensions, normalize_script_owner,
};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::script_repository::ScriptRepository;

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::{
    character_scope_lock_key, lock_host_variable_scope, lock_host_variable_scopes,
    resolve_registered_character_stem,
};

/// Native service managing SQLite v7 TavernHelper background scripts (`global` / `preset` / `character`),
/// composite `(scope_kind, owner_id, id)` isolation, SHA-256 execution approvals, button bar updates,
/// and privacy-filtered card/preset import-export.
pub struct ScriptService {
    script_repository: Arc<dyn ScriptRepository>,
    character_repository: Arc<dyn CharacterRepository>,
    preset_repository: Arc<dyn PresetRepository>,
}

impl ScriptService {
    pub fn new(
        script_repository: Arc<dyn ScriptRepository>,
        character_repository: Arc<dyn CharacterRepository>,
        preset_repository: Arc<dyn PresetRepository>,
    ) -> Self {
        Self {
            script_repository,
            character_repository,
            preset_repository,
        }
    }

    /// Resolves the canonical owner key for a script scope.
    /// For `Character`, normalizes display names / `.png` avatars onto the registered avatar stem.
    pub async fn canonical_owner_id(
        &self,
        scope: ScriptScopeKind,
        raw_owner_id: &str,
    ) -> Result<String, ApplicationError> {
        let owner = normalize_script_owner(scope, raw_owner_id);
        if scope != ScriptScopeKind::Character || owner.is_empty() {
            return Ok(owner);
        }
        if let Some(stem) =
            resolve_registered_character_stem(self.character_repository.as_ref(), &owner).await?
        {
            return Ok(stem);
        }
        Ok(owner)
    }

    pub async fn list_scope_scripts(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<Vec<ScriptRecord>, ApplicationError> {
        let owner = self.canonical_owner_id(scope, owner_id).await?;
        // Serialize character script auto-seeding against `CharacterService::replace_character`
        // / `rename_character` / `delete_character` under the shared `2_character:{owner}` lock
        // (P1-R6-09).
        let _char_guard = if scope == ScriptScopeKind::Character && !owner.is_empty() {
            Some(lock_host_variable_scope(&character_scope_lock_key(&owner)).await)
        } else {
            None
        };
        let existing = self.script_repository.list_by_scope(scope, &owner).await?;
        if !existing.is_empty() || scope == ScriptScopeKind::Global || owner.is_empty() {
            return Ok(existing);
        }
        if self
            .script_repository
            .is_scope_seeded(scope, &owner)
            .await?
        {
            return Ok(Vec::new());
        }
        // Only auto-seed when the underlying character/preset asset actually exists and contains
        // embedded scripts; never poison seed state on missing or empty assets.
        let extracted = match scope {
            ScriptScopeKind::Character => self.extract_character_scripts(&owner).await?,
            ScriptScopeKind::Preset => self.extract_preset_scripts(&owner).await?,
            ScriptScopeKind::Global => None,
        };
        let Some(scripts) = extracted else {
            return Ok(Vec::new());
        };
        if scripts.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .script_repository
            .seed_scope_once(scope, &owner, scripts)
            .await?)
    }

    /// Returns all scripts across active scopes in canonical lifecycle order:
    /// `global` -> `preset` -> `character`.
    pub async fn list_active_scripts(
        &self,
        preset_name: Option<&str>,
        character_id_or_name: Option<&str>,
    ) -> Result<Vec<ScriptRecord>, ApplicationError> {
        let mut all = self.list_scope_scripts(ScriptScopeKind::Global, "").await?;
        if let Some(preset) = preset_name.map(str::trim).filter(|s| !s.is_empty()) {
            all.extend(
                self.list_scope_scripts(ScriptScopeKind::Preset, preset)
                    .await?,
            );
        }
        if let Some(character) = character_id_or_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            all.extend(
                self.list_scope_scripts(ScriptScopeKind::Character, character)
                    .await?,
            );
        }
        Ok(all)
    }

    pub async fn get_script(
        &self,
        key: &ScriptKey,
    ) -> Result<Option<ScriptRecord>, ApplicationError> {
        let canonical = self.canonical_key(key).await?;
        let _char_guard = if canonical.scope_kind == ScriptScopeKind::Character
            && !canonical.owner_id.is_empty()
        {
            Some(lock_host_variable_scope(&character_scope_lock_key(&canonical.owner_id)).await)
        } else {
            None
        };
        Ok(self.script_repository.get(&canonical).await?)
    }

    pub async fn upsert_script(
        &self,
        mut script: ScriptRecord,
    ) -> Result<ScriptRecord, ApplicationError> {
        script.owner_id = self
            .canonical_owner_id(script.scope_kind, &script.owner_id)
            .await?;
        let _char_guard =
            if script.scope_kind == ScriptScopeKind::Character && !script.owner_id.is_empty() {
                Some(lock_host_variable_scope(&character_scope_lock_key(&script.owner_id)).await)
            } else {
                None
            };
        Ok(self.script_repository.upsert(script).await?)
    }

    pub async fn replace_scope_scripts(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
        scripts: Vec<ScriptRecord>,
    ) -> Result<Vec<ScriptRecord>, ApplicationError> {
        self.replace_scope_scripts_with_data_guard(scope, owner_id, scripts, None)
            .await
    }

    /// Replaces all scripts in `(scope, owner_id)` with an optional atomic foreign-data guard:
    /// when `preserve_foreign_data_except_script_id` is `Some(caller_id)`, existing sibling
    /// scripts keep their persisted `data_json` inside the SQLite transaction (P1-R5-03).
    pub async fn replace_scope_scripts_with_data_guard(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
        scripts: Vec<ScriptRecord>,
        preserve_foreign_data_except_script_id: Option<&str>,
    ) -> Result<Vec<ScriptRecord>, ApplicationError> {
        let owner = self.canonical_owner_id(scope, owner_id).await?;
        let _char_guard = if scope == ScriptScopeKind::Character && !owner.is_empty() {
            Some(lock_host_variable_scope(&character_scope_lock_key(&owner)).await)
        } else {
            None
        };
        Ok(self
            .script_repository
            .replace_scope_with_data_guard(
                scope,
                &owner,
                scripts,
                preserve_foreign_data_except_script_id,
            )
            .await?)
    }

    pub async fn delete_script(&self, key: &ScriptKey) -> Result<usize, ApplicationError> {
        let canonical = self.canonical_key(key).await?;
        let _char_guard = if canonical.scope_kind == ScriptScopeKind::Character
            && !canonical.owner_id.is_empty()
        {
            Some(lock_host_variable_scope(&character_scope_lock_key(&canonical.owner_id)).await)
        } else {
            None
        };
        Ok(self.script_repository.delete(&canonical).await?)
    }

    pub async fn approve_script(
        &self,
        key: &ScriptKey,
        expected_sha256: &str,
    ) -> Result<ScriptRecord, ApplicationError> {
        let canonical = self.canonical_key(key).await?;
        let _char_guard = if canonical.scope_kind == ScriptScopeKind::Character
            && !canonical.owner_id.is_empty()
        {
            Some(lock_host_variable_scope(&character_scope_lock_key(&canonical.owner_id)).await)
        } else {
            None
        };
        Ok(self
            .script_repository
            .approve(&canonical, expected_sha256)
            .await?)
    }

    pub async fn revoke_script_approval(
        &self,
        key: &ScriptKey,
    ) -> Result<ScriptRecord, ApplicationError> {
        let canonical = self.canonical_key(key).await?;
        let _char_guard = if canonical.scope_kind == ScriptScopeKind::Character
            && !canonical.owner_id.is_empty()
        {
            Some(lock_host_variable_scope(&character_scope_lock_key(&canonical.owner_id)).await)
        } else {
            None
        };
        Ok(self.script_repository.revoke_approval(&canonical).await?)
    }

    pub async fn update_script_buttons(
        &self,
        key: &ScriptKey,
        buttons: Vec<ScriptButton>,
    ) -> Result<ScriptRecord, ApplicationError> {
        let canonical = self.canonical_key(key).await?;
        let _char_guard = if canonical.scope_kind == ScriptScopeKind::Character
            && !canonical.owner_id.is_empty()
        {
            Some(lock_host_variable_scope(&character_scope_lock_key(&canonical.owner_id)).await)
        } else {
            None
        };
        Ok(self
            .script_repository
            .update_buttons(&canonical, buttons)
            .await?)
    }

    pub async fn export_scope_scripts(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<Value, ApplicationError> {
        let records = self.list_scope_scripts(scope, owner_id).await?;
        Ok(export_scripts_to_tavern_helper_value(&records))
    }

    pub async fn clear_scope_seed_state(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<(), ApplicationError> {
        let owner = self.canonical_owner_id(scope, owner_id).await?;
        let _char_guard = if scope == ScriptScopeKind::Character && !owner.is_empty() {
            Some(lock_host_variable_scope(&character_scope_lock_key(&owner)).await)
        } else {
            None
        };
        Ok(self
            .script_repository
            .clear_scope_seed_state(scope, &owner)
            .await?)
    }

    pub async fn has_scope_scripts(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<bool, ApplicationError> {
        let _char_guard = if scope == ScriptScopeKind::Character && !owner_id.is_empty() {
            Some(lock_host_variable_scope(&character_scope_lock_key(owner_id)).await)
        } else {
            None
        };
        self.has_scope_scripts_unlocked(scope, owner_id).await
    }

    pub(crate) async fn has_scope_scripts_unlocked(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<bool, ApplicationError> {
        let records = self
            .script_repository
            .list_by_scope(scope, owner_id)
            .await?;
        Ok(!records.is_empty())
    }

    pub async fn delete_scope(
        &self,
        scope: ScriptScopeKind,
        owner_id: &str,
    ) -> Result<usize, ApplicationError> {
        let owner = self.canonical_owner_id(scope, owner_id).await?;
        let _char_guard = if scope == ScriptScopeKind::Character && !owner.is_empty() {
            Some(lock_host_variable_scope(&character_scope_lock_key(&owner)).await)
        } else {
            None
        };
        Ok(self.script_repository.delete_scope(scope, &owner).await?)
    }

    /// Deletes a script scope using an already-canonicalized frozen owner ID without
    /// re-resolving against the character repository (prevents post-delete display-name fallback).
    pub async fn delete_scope_exact(
        &self,
        scope: ScriptScopeKind,
        canonical_owner_id: &str,
    ) -> Result<usize, ApplicationError> {
        let _char_guard = if scope == ScriptScopeKind::Character && !canonical_owner_id.is_empty() {
            Some(lock_host_variable_scope(&character_scope_lock_key(canonical_owner_id)).await)
        } else {
            None
        };
        self.delete_scope_exact_unlocked(scope, canonical_owner_id)
            .await
    }

    /// Same as [`Self::delete_scope_exact`] when the caller ALREADY holds the canonical
    /// `2_character:{canonical_owner_id}` scope lock (prevents re-entrant lock deadlock).
    pub(crate) async fn delete_scope_exact_unlocked(
        &self,
        scope: ScriptScopeKind,
        canonical_owner_id: &str,
    ) -> Result<usize, ApplicationError> {
        Ok(self
            .script_repository
            .delete_scope(scope, canonical_owner_id)
            .await?)
    }

    pub async fn snapshot_scope_exact(
        &self,
        scope: ScriptScopeKind,
        canonical_owner_id: &str,
    ) -> Result<tt_ports::repositories::script_repository::ScriptScopeSnapshot, ApplicationError>
    {
        let _char_guard = if scope == ScriptScopeKind::Character && !canonical_owner_id.is_empty() {
            Some(lock_host_variable_scope(&character_scope_lock_key(canonical_owner_id)).await)
        } else {
            None
        };
        Ok(self
            .script_repository
            .snapshot_scope(scope, canonical_owner_id)
            .await?)
    }

    pub async fn restore_scope_snapshot_exact(
        &self,
        scope: ScriptScopeKind,
        canonical_owner_id: &str,
        snapshot: tt_ports::repositories::script_repository::ScriptScopeSnapshot,
    ) -> Result<(), ApplicationError> {
        let _char_guard = if scope == ScriptScopeKind::Character && !canonical_owner_id.is_empty() {
            Some(lock_host_variable_scope(&character_scope_lock_key(canonical_owner_id)).await)
        } else {
            None
        };
        Ok(self
            .script_repository
            .restore_scope_snapshot(scope, canonical_owner_id, snapshot)
            .await?)
    }

    pub async fn rename_scope_owner(
        &self,
        scope: ScriptScopeKind,
        old_owner_id: &str,
        new_owner_id: &str,
    ) -> Result<usize, ApplicationError> {
        let old_owner = self.canonical_owner_id(scope, old_owner_id).await?;
        let new_owner = self.canonical_owner_id(scope, new_owner_id).await?;
        let _char_guards = if scope == ScriptScopeKind::Character {
            let mut keys = Vec::new();
            if !old_owner.is_empty() {
                keys.push(character_scope_lock_key(&old_owner));
            }
            if !new_owner.is_empty() {
                keys.push(character_scope_lock_key(&new_owner));
            }
            lock_host_variable_scopes(&keys).await
        } else {
            Vec::new()
        };
        self.rename_scope_owner_exact_unlocked(scope, &old_owner, &new_owner)
            .await
    }

    /// Renames a script scope owner using already-frozen canonical owner IDs without
    /// re-resolving against the character repository after rename.
    pub async fn rename_scope_owner_exact(
        &self,
        scope: ScriptScopeKind,
        old_canonical_owner_id: &str,
        new_canonical_owner_id: &str,
    ) -> Result<usize, ApplicationError> {
        let _char_guards = if scope == ScriptScopeKind::Character {
            let mut keys = Vec::new();
            if !old_canonical_owner_id.is_empty() {
                keys.push(character_scope_lock_key(old_canonical_owner_id));
            }
            if !new_canonical_owner_id.is_empty() {
                keys.push(character_scope_lock_key(new_canonical_owner_id));
            }
            lock_host_variable_scopes(&keys).await
        } else {
            Vec::new()
        };
        self.rename_scope_owner_exact_unlocked(
            scope,
            old_canonical_owner_id,
            new_canonical_owner_id,
        )
        .await
    }

    /// Same as [`Self::rename_scope_owner_exact`] when the caller ALREADY holds canonical
    /// `2_character:*` locks for both owners.
    pub(crate) async fn rename_scope_owner_exact_unlocked(
        &self,
        scope: ScriptScopeKind,
        old_canonical_owner_id: &str,
        new_canonical_owner_id: &str,
    ) -> Result<usize, ApplicationError> {
        Ok(self
            .script_repository
            .rename_scope_owner(scope, old_canonical_owner_id, new_canonical_owner_id)
            .await?)
    }

    async fn canonical_key(&self, key: &ScriptKey) -> Result<ScriptKey, ApplicationError> {
        let owner = self
            .canonical_owner_id(key.scope_kind, &key.owner_id)
            .await?;
        Ok(ScriptKey::new(key.scope_kind, owner, &key.id)?)
    }

    async fn extract_character_scripts(
        &self,
        character_stem: &str,
    ) -> Result<Option<Vec<ScriptRecord>>, ApplicationError> {
        let Some(character) = crate::services::prompt_template_service::load_optional_character(
            self.character_repository.as_ref(),
            character_stem,
        )
        .await?
        else {
            return Ok(None);
        };
        Ok(Some(extract_scripts_from_extensions(
            character.data.extensions.as_map(),
            ScriptScopeKind::Character,
            character_stem,
            chrono::Utc::now().timestamp_millis(),
        )))
    }

    async fn extract_preset_scripts(
        &self,
        preset_name: &str,
    ) -> Result<Option<Vec<ScriptRecord>>, ApplicationError> {
        let doc = match self
            .preset_repository
            .get_preset(preset_name, &PresetType::OpenAI)
            .await?
        {
            Some(doc) => doc,
            None => match self
                .preset_repository
                .get_default_preset(preset_name, &PresetType::OpenAI)
                .await?
            {
                Some(doc) => doc,
                None => return Ok(None),
            },
        };
        let raw: Value = serde_json::from_slice(&doc.to_vec()).map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to parse preset `{preset_name}` JSON while extracting scripts: {err}"
            ))
        })?;
        let Some(extensions) = raw.get("extensions").and_then(Value::as_object) else {
            return Ok(Some(Vec::new()));
        };
        let ext_map: &Map<String, Value> = extensions;
        Ok(Some(extract_scripts_from_extensions(
            ext_map,
            ScriptScopeKind::Preset,
            preset_name,
            chrono::Utc::now().timestamp_millis(),
        )))
    }
}
