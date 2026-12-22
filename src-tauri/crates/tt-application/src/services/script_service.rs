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
    HostVariableScopeCoordinator, character_scope_lock_key, resolve_registered_character_stem,
};

/// Native service managing SQLite v7 TavernHelper background scripts (`global` / `preset` / `character`),
/// composite `(scope_kind, owner_id, id)` isolation, SHA-256 execution approvals, button bar updates,
/// and privacy-filtered card/preset import-export.
pub struct ScriptService {
    script_repository: Arc<dyn ScriptRepository>,
    character_repository: Arc<dyn CharacterRepository>,
    preset_repository: Arc<dyn PresetRepository>,
    host_scope_coordinator: Arc<HostVariableScopeCoordinator>,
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
            host_scope_coordinator: Arc::new(HostVariableScopeCoordinator::new()),
        }
    }

    pub fn with_host_scope_coordinator(
        mut self,
        coordinator: Arc<HostVariableScopeCoordinator>,
    ) -> Self {
        self.host_scope_coordinator = coordinator;
        self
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&owner))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&canonical.owner_id))
                    .await,
            )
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
                Some(
                    self.host_scope_coordinator
                        .lock_scope(&character_scope_lock_key(&script.owner_id))
                        .await,
                )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&owner))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&canonical.owner_id))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&canonical.owner_id))
                    .await,
            )
        } else {
            None
        };
        if let Some(existing) = self.script_repository.get(&canonical).await?
            && existing.is_folder
        {
            return Err(ApplicationError::ValidationError(format!(
                "Cannot approve script folder `{}`",
                canonical.canonical_instance_key()
            )));
        }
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&canonical.owner_id))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&canonical.owner_id))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&owner))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(owner_id))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&owner))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(canonical_owner_id))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(canonical_owner_id))
                    .await,
            )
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
            Some(
                self.host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(canonical_owner_id))
                    .await,
            )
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
            self.host_scope_coordinator.lock_scopes(&keys).await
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
            self.host_scope_coordinator.lock_scopes(&keys).await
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

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use serde_json::{Map, Value, json};
    use tt_domain::errors::DomainError;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::character::Character;
    use tt_domain::models::preset::PresetType;
    use tt_domain::models::script::{
        ScriptButton, ScriptExportPolicy, ScriptKey, ScriptRecord, ScriptScopeKind,
        collect_subtree_ids, compute_script_sha256, normalize_script_owner,
        populate_effective_enabled, validate_script_tree,
    };
    use tt_ports::avatar_images::ImageCrop;
    use tt_ports::repositories::character_repository::{
        CharacterChat, CharacterCreateResult, CharacterRepository,
    };
    use tt_ports::repositories::preset_repository::PresetRepository;
    use tt_ports::repositories::script_repository::{
        ScriptDataMutator, ScriptRepository, ScriptScopeSnapshot,
    };

    use super::ScriptService;
    use crate::errors::ApplicationError;

    #[derive(Default)]
    struct InMemoryScriptState {
        scopes: HashMap<(ScriptScopeKind, String), Vec<ScriptRecord>>,
        seeded: HashSet<(ScriptScopeKind, String)>,
    }

    #[derive(Default)]
    struct InMemoryScriptRepository {
        state: Mutex<InMemoryScriptState>,
    }

    impl InMemoryScriptRepository {
        fn normalize_for_write(
            mut script: ScriptRecord,
            existing: Option<(String, Option<String>)>,
        ) -> Result<ScriptRecord, DomainError> {
            let key = script.key()?;
            script.id = key.id;
            script.owner_id = key.owner_id;
            script.parent_id = script
                .parent_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            script.content_sha256 = compute_script_sha256(&script.content);
            script.approved_sha256 = match existing {
                Some((prev_sha, prev_approved)) if prev_sha == script.content_sha256 => {
                    prev_approved.filter(|a| a == &script.content_sha256)
                }
                _ => None,
            };
            Ok(script)
        }
    }

    #[async_trait]
    impl ScriptRepository for InMemoryScriptRepository {
        async fn list_by_scope(
            &self,
            scope: ScriptScopeKind,
            owner_id: &str,
        ) -> Result<Vec<ScriptRecord>, DomainError> {
            let owner = normalize_script_owner(scope, owner_id);
            let mut list = self
                .state
                .lock()
                .unwrap()
                .scopes
                .get(&(scope, owner))
                .cloned()
                .unwrap_or_default();
            list.sort_by(|a, b| {
                a.display_order
                    .cmp(&b.display_order)
                    .then_with(|| a.id.cmp(&b.id))
            });
            populate_effective_enabled(&mut list);
            Ok(list)
        }

        async fn get(&self, key: &ScriptKey) -> Result<Option<ScriptRecord>, DomainError> {
            let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
            let records = self.list_by_scope(key.scope_kind, &key.owner_id).await?;
            Ok(records.into_iter().find(|rec| rec.id == key.id))
        }

        async fn upsert(&self, script: ScriptRecord) -> Result<ScriptRecord, DomainError> {
            let key = script.key()?;
            let mut guard = self.state.lock().unwrap();
            let scope_key = (key.scope_kind, key.owner_id.clone());
            let mut records = guard.scopes.get(&scope_key).cloned().unwrap_or_default();
            let existing = records
                .iter()
                .find(|r| r.id == key.id)
                .map(|r| (r.content_sha256.clone(), r.approved_sha256.clone()));
            let normalized = Self::normalize_for_write(script, existing)?;
            if let Some(slot) = records.iter_mut().find(|r| r.id == normalized.id) {
                *slot = normalized.clone();
            } else {
                records.push(normalized.clone());
            }
            validate_script_tree(key.scope_kind, &key.owner_id, &records)?;
            populate_effective_enabled(&mut records);
            let out = records
                .iter()
                .find(|r| r.id == normalized.id)
                .cloned()
                .unwrap_or(normalized);
            guard.scopes.insert(scope_key.clone(), records);
            if key.scope_kind != ScriptScopeKind::Global && !key.owner_id.is_empty() {
                guard.seeded.insert(scope_key);
            }
            Ok(out)
        }

        async fn replace_scope_with_data_guard(
            &self,
            scope: ScriptScopeKind,
            owner_id: &str,
            scripts: Vec<ScriptRecord>,
            _preserve_foreign_data_except_script_id: Option<&str>,
        ) -> Result<Vec<ScriptRecord>, DomainError> {
            let owner = normalize_script_owner(scope, owner_id);
            let mut guard = self.state.lock().unwrap();
            let scope_key = (scope, owner.clone());
            let prev_map: HashMap<String, (String, Option<String>)> = guard
                .scopes
                .get(&scope_key)
                .into_iter()
                .flatten()
                .map(|r| {
                    (
                        r.id.clone(),
                        (r.content_sha256.clone(), r.approved_sha256.clone()),
                    )
                })
                .collect();
            let mut normalized = Vec::with_capacity(scripts.len());
            for mut rec in scripts {
                rec.scope_kind = scope;
                rec.owner_id = owner.clone();
                let prev = prev_map.get(rec.id.trim()).cloned();
                normalized.push(Self::normalize_for_write(rec, prev)?);
            }
            validate_script_tree(scope, &owner, &normalized)?;
            populate_effective_enabled(&mut normalized);
            guard.scopes.insert(scope_key.clone(), normalized.clone());
            if scope != ScriptScopeKind::Global && !owner.is_empty() {
                guard.seeded.insert(scope_key);
            }
            Ok(normalized)
        }

        async fn snapshot_scope(
            &self,
            scope: ScriptScopeKind,
            owner_id: &str,
        ) -> Result<ScriptScopeSnapshot, DomainError> {
            let owner = normalize_script_owner(scope, owner_id);
            let guard = self.state.lock().unwrap();
            let scope_key = (scope, owner);
            Ok(ScriptScopeSnapshot {
                scripts: guard.scopes.get(&scope_key).cloned().unwrap_or_default(),
                was_seeded: guard.seeded.contains(&scope_key),
            })
        }

        async fn restore_scope_snapshot(
            &self,
            scope: ScriptScopeKind,
            owner_id: &str,
            snapshot: ScriptScopeSnapshot,
        ) -> Result<(), DomainError> {
            let owner = normalize_script_owner(scope, owner_id);
            let mut guard = self.state.lock().unwrap();
            let scope_key = (scope, owner);
            guard.scopes.insert(scope_key.clone(), snapshot.scripts);
            if snapshot.was_seeded {
                guard.seeded.insert(scope_key);
            } else {
                guard.seeded.remove(&scope_key);
            }
            Ok(())
        }

        async fn seed_scope_once(
            &self,
            scope: ScriptScopeKind,
            owner_id: &str,
            scripts: Vec<ScriptRecord>,
        ) -> Result<Vec<ScriptRecord>, DomainError> {
            let owner = normalize_script_owner(scope, owner_id);
            let mut guard = self.state.lock().unwrap();
            let scope_key = (scope, owner.clone());
            if guard.seeded.contains(&scope_key)
                || guard
                    .scopes
                    .get(&scope_key)
                    .is_some_and(|existing| !existing.is_empty())
                || scripts.is_empty()
            {
                return Ok(Vec::new());
            }
            let mut normalized = Vec::with_capacity(scripts.len());
            for mut rec in scripts {
                rec.scope_kind = scope;
                rec.owner_id = owner.clone();
                normalized.push(Self::normalize_for_write(rec, None)?);
            }
            validate_script_tree(scope, &owner, &normalized)?;
            populate_effective_enabled(&mut normalized);
            guard.scopes.insert(scope_key.clone(), normalized.clone());
            if scope != ScriptScopeKind::Global && !owner.is_empty() {
                guard.seeded.insert(scope_key);
            }
            Ok(normalized)
        }

        async fn is_scope_seeded(
            &self,
            scope: ScriptScopeKind,
            owner_id: &str,
        ) -> Result<bool, DomainError> {
            let owner = normalize_script_owner(scope, owner_id);
            Ok(self.state.lock().unwrap().seeded.contains(&(scope, owner)))
        }

        async fn clear_scope_seed_state(
            &self,
            scope: ScriptScopeKind,
            owner_id: &str,
        ) -> Result<(), DomainError> {
            let owner = normalize_script_owner(scope, owner_id);
            self.state.lock().unwrap().seeded.remove(&(scope, owner));
            Ok(())
        }

        async fn delete_scope(
            &self,
            scope: ScriptScopeKind,
            owner_id: &str,
        ) -> Result<usize, DomainError> {
            let owner = normalize_script_owner(scope, owner_id);
            let mut guard = self.state.lock().unwrap();
            let scope_key = (scope, owner);
            guard.seeded.remove(&scope_key);
            Ok(guard.scopes.remove(&scope_key).map_or(0, |v| v.len()))
        }

        async fn rename_scope_owner(
            &self,
            scope: ScriptScopeKind,
            old_owner_id: &str,
            new_owner_id: &str,
        ) -> Result<usize, DomainError> {
            let old_owner = normalize_script_owner(scope, old_owner_id);
            let new_owner = normalize_script_owner(scope, new_owner_id);
            let mut guard = self.state.lock().unwrap();
            let old_key = (scope, old_owner);
            let new_key = (scope, new_owner.clone());
            let mut moved = guard.scopes.remove(&old_key).unwrap_or_default();
            let count = moved.len();
            for rec in &mut moved {
                rec.owner_id = new_owner.clone();
            }
            if count > 0 {
                guard.scopes.insert(new_key.clone(), moved);
            }
            if guard.seeded.remove(&old_key) {
                guard.seeded.insert(new_key);
            }
            Ok(count)
        }

        async fn delete(&self, key: &ScriptKey) -> Result<usize, DomainError> {
            let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
            let mut guard = self.state.lock().unwrap();
            let scope_key = (key.scope_kind, key.owner_id.clone());
            let Some(records) = guard.scopes.get_mut(&scope_key) else {
                return Ok(0);
            };
            if !records.iter().any(|r| r.id == key.id) {
                return Ok(0);
            }
            let subtree: HashSet<String> =
                collect_subtree_ids(records, &key.id).into_iter().collect();
            let before = records.len();
            records.retain(|r| !subtree.contains(&r.id));
            let removed = before - records.len();
            if key.scope_kind != ScriptScopeKind::Global && !key.owner_id.is_empty() {
                guard.seeded.insert(scope_key);
            }
            Ok(removed)
        }

        async fn approve(
            &self,
            key: &ScriptKey,
            expected_sha256: &str,
        ) -> Result<ScriptRecord, DomainError> {
            let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
            let expected = expected_sha256.trim().to_ascii_lowercase();
            if expected.is_empty() {
                return Err(DomainError::InvalidData(
                    "expected_sha256 must not be empty when approving a script".to_string(),
                ));
            }
            let mut guard = self.state.lock().unwrap();
            let scope_key = (key.scope_kind, key.owner_id.clone());
            let records = guard.scopes.get_mut(&scope_key).ok_or_else(|| {
                DomainError::NotFound(format!(
                    "Script `{}` not found",
                    key.canonical_instance_key()
                ))
            })?;
            let rec = records.iter_mut().find(|r| r.id == key.id).ok_or_else(|| {
                DomainError::NotFound(format!(
                    "Script `{}` not found",
                    key.canonical_instance_key()
                ))
            })?;
            if rec.content_sha256 != expected {
                return Err(DomainError::InvalidData(format!(
                    "Script `{}` source digest changed (expected `{expected}`, current `{}`)",
                    key.canonical_instance_key(),
                    rec.content_sha256
                )));
            }
            rec.approved_sha256 = Some(rec.content_sha256.clone());
            Ok(rec.clone())
        }

        async fn revoke_approval(&self, key: &ScriptKey) -> Result<ScriptRecord, DomainError> {
            let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
            let mut guard = self.state.lock().unwrap();
            let scope_key = (key.scope_kind, key.owner_id.clone());
            let records = guard.scopes.get_mut(&scope_key).ok_or_else(|| {
                DomainError::NotFound(format!(
                    "Script `{}` not found",
                    key.canonical_instance_key()
                ))
            })?;
            let rec = records.iter_mut().find(|r| r.id == key.id).ok_or_else(|| {
                DomainError::NotFound(format!(
                    "Script `{}` not found",
                    key.canonical_instance_key()
                ))
            })?;
            rec.approved_sha256 = None;
            Ok(rec.clone())
        }

        async fn update_buttons(
            &self,
            key: &ScriptKey,
            buttons: Vec<ScriptButton>,
        ) -> Result<ScriptRecord, DomainError> {
            let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
            let mut guard = self.state.lock().unwrap();
            let scope_key = (key.scope_kind, key.owner_id.clone());
            let records = guard.scopes.get_mut(&scope_key).ok_or_else(|| {
                DomainError::NotFound(format!(
                    "Script `{}` not found",
                    key.canonical_instance_key()
                ))
            })?;
            let rec = records.iter_mut().find(|r| r.id == key.id).ok_or_else(|| {
                DomainError::NotFound(format!(
                    "Script `{}` not found",
                    key.canonical_instance_key()
                ))
            })?;
            rec.buttons = buttons;
            Ok(rec.clone())
        }

        async fn get_data(
            &self,
            key: &ScriptKey,
        ) -> Result<Option<Map<String, Value>>, DomainError> {
            Ok(self.get(key).await?.map(|r| r.data))
        }

        async fn mutate_data(
            &self,
            key: &ScriptKey,
            mutator: ScriptDataMutator,
        ) -> Result<Option<Map<String, Value>>, DomainError> {
            let key = ScriptKey::new(key.scope_kind, &key.owner_id, &key.id)?;
            let mut guard = self.state.lock().unwrap();
            let scope_key = (key.scope_kind, key.owner_id.clone());
            let Some(rec) = guard
                .scopes
                .get_mut(&scope_key)
                .and_then(|list| list.iter_mut().find(|r| r.id == key.id))
            else {
                return Ok(None);
            };
            let next = mutator(rec.data.clone())?;
            rec.data = next.clone();
            Ok(Some(next))
        }
    }

    #[derive(Default)]
    struct StubCharacterRepository {
        characters: Mutex<HashMap<String, Character>>,
    }

    impl StubCharacterRepository {
        fn insert(&self, stem: &str, display_name: &str, extensions: Value) {
            let character = Character::from_card_value(&json!({
                "name": display_name,
                "avatar": format!("{stem}.png"),
                "data": {
                    "name": display_name,
                    "extensions": extensions,
                },
            }))
            .expect("valid character card");
            self.characters
                .lock()
                .unwrap()
                .insert(stem.to_string(), character);
        }
    }

    #[async_trait]
    impl CharacterRepository for StubCharacterRepository {
        async fn find_by_name(&self, name: &str) -> Result<Character, DomainError> {
            self.characters
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(format!("character `{name}` not found")))
        }

        async fn find_all(&self, _shallow: bool) -> Result<Vec<Character>, DomainError> {
            Ok(self.characters.lock().unwrap().values().cloned().collect())
        }

        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            Ok(self
                .characters
                .lock()
                .unwrap()
                .values()
                .map(|c| c.avatar.clone())
                .collect())
        }

        async fn delete(&self, _name: &str, _delete_chats: bool) -> Result<(), DomainError> {
            unimplemented!()
        }

        async fn write_character_card_json(
            &self,
            _name: &str,
            _character_card_json: &str,
            _avatar_path: Option<&Path>,
            _crop: Option<ImageCrop>,
        ) -> Result<Character, DomainError> {
            unimplemented!()
        }

        async fn rename(&self, _old_name: &str, _new_name: &str) -> Result<Character, DomainError> {
            unimplemented!()
        }

        async fn duplicate(&self, _name: &str) -> Result<Character, DomainError> {
            unimplemented!()
        }

        async fn import_character(
            &self,
            _file_path: &Path,
            _preserve_file_name: Option<String>,
        ) -> Result<Character, DomainError> {
            unimplemented!()
        }

        async fn replace_character(
            &self,
            _file_path: &Path,
            _name: &str,
            _primary_lorebook: &str,
        ) -> Result<Character, DomainError> {
            unimplemented!()
        }

        async fn read_character_card_json(&self, _name: &str) -> Result<String, DomainError> {
            unimplemented!()
        }

        async fn export_character_png_bytes(
            &self,
            _name: &str,
            _character_card_json: &str,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }

        async fn create_with_avatar(
            &self,
            _file_name: &str,
            _character_card_json: &str,
            _avatar_path: Option<&Path>,
            _crop: Option<ImageCrop>,
        ) -> Result<CharacterCreateResult, DomainError> {
            unimplemented!()
        }

        async fn get_character_chats(
            &self,
            _name: &str,
            _simple: bool,
        ) -> Result<Vec<CharacterChat>, DomainError> {
            unimplemented!()
        }

        async fn clear_cache(&self) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct StubPresetRepository {
        user_presets: Mutex<HashMap<String, JsonDocument>>,
        default_presets: Mutex<HashMap<String, JsonDocument>>,
    }

    impl StubPresetRepository {
        fn insert_user(&self, name: &str, doc: Value) {
            let raw = serde_json::to_vec(&doc).unwrap();
            self.user_presets
                .lock()
                .unwrap()
                .insert(name.to_string(), JsonDocument::parse(&raw).unwrap());
        }
    }

    #[async_trait]
    impl PresetRepository for StubPresetRepository {
        async fn save_preset(
            &self,
            _name: &str,
            _preset_type: &PresetType,
            _preset: JsonDocument,
        ) -> Result<(), DomainError> {
            Ok(())
        }

        async fn delete_preset(
            &self,
            _name: &str,
            _preset_type: &PresetType,
        ) -> Result<(), DomainError> {
            Ok(())
        }

        async fn preset_exists(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<bool, DomainError> {
            Ok(*preset_type == PresetType::OpenAI
                && self.user_presets.lock().unwrap().contains_key(name))
        }

        async fn get_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, DomainError> {
            if *preset_type != PresetType::OpenAI {
                return Ok(None);
            }
            Ok(self.user_presets.lock().unwrap().get(name).cloned())
        }

        async fn get_default_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, DomainError> {
            if *preset_type != PresetType::OpenAI {
                return Ok(None);
            }
            Ok(self.default_presets.lock().unwrap().get(name).cloned())
        }
    }

    fn make_service() -> (
        ScriptService,
        Arc<InMemoryScriptRepository>,
        Arc<StubCharacterRepository>,
        Arc<StubPresetRepository>,
    ) {
        let script_repo = Arc::new(InMemoryScriptRepository::default());
        let char_repo = Arc::new(StubCharacterRepository::default());
        let preset_repo = Arc::new(StubPresetRepository::default());
        let service =
            ScriptService::new(script_repo.clone(), char_repo.clone(), preset_repo.clone());
        (service, script_repo, char_repo, preset_repo)
    }

    fn make_script(
        scope_kind: ScriptScopeKind,
        owner_id: &str,
        id: &str,
        name: &str,
        content: &str,
        is_folder: bool,
    ) -> ScriptRecord {
        ScriptRecord {
            id: id.to_string(),
            scope_kind,
            owner_id: owner_id.to_string(),
            parent_id: None,
            is_folder,
            name: name.to_string(),
            enabled: true,
            effective_enabled: true,
            content: content.to_string(),
            content_sha256: compute_script_sha256(content),
            approved_sha256: None,
            info: String::new(),
            button_enabled: true,
            buttons: vec![ScriptButton {
                name: "Run".to_string(),
                visible: true,
            }],
            data: Map::new(),
            export_with: ScriptExportPolicy::default(),
            display_order: 0,
            updated_at_ms: 0,
        }
    }

    #[tokio::test]
    async fn canonical_owner_id_normalizes_scopes_avatars_display_names_and_rejects_invalid() {
        let (service, _, char_repo, _) = make_service();
        char_repo.insert("seraphina_01", "Lady Seraphina", json!({}));
        char_repo.insert("twin_a", "Twin", json!({}));
        char_repo.insert("twin_b", "Twin", json!({}));

        assert_eq!(
            service
                .canonical_owner_id(ScriptScopeKind::Global, "ignored-owner")
                .await
                .unwrap(),
            ""
        );
        assert_eq!(
            service
                .canonical_owner_id(ScriptScopeKind::Preset, "  MainPreset  ")
                .await
                .unwrap(),
            "MainPreset"
        );
        assert_eq!(
            service
                .canonical_owner_id(ScriptScopeKind::Character, "seraphina_01.png")
                .await
                .unwrap(),
            "seraphina_01"
        );
        assert_eq!(
            service
                .canonical_owner_id(ScriptScopeKind::Character, "Lady Seraphina")
                .await
                .unwrap(),
            "seraphina_01"
        );
        assert_eq!(
            service
                .canonical_owner_id(ScriptScopeKind::Character, "UnregisteredChar")
                .await
                .unwrap(),
            "UnregisteredChar"
        );

        let ambiguous = service
            .canonical_owner_id(ScriptScopeKind::Character, "Twin")
            .await
            .expect_err("ambiguous display name must fail");
        assert!(matches!(ambiguous, ApplicationError::ValidationError(_)));

        let traversal = service
            .canonical_owner_id(ScriptScopeKind::Character, "../escape")
            .await
            .expect_err("path traversal must fail");
        assert!(matches!(traversal, ApplicationError::ValidationError(_)));
    }

    #[tokio::test]
    async fn upsert_approval_revocation_digest_mismatch_and_folder_rejection() {
        let (service, _, char_repo, _) = make_service();
        char_repo.insert("hero_stem", "Hero Display", json!({}));

        // Upsert via display name resolves to canonical stem and strips any smuggled approval.
        let mut initial = make_script(
            ScriptScopeKind::Character,
            "Hero Display",
            "hud",
            "HUD v1",
            "console.log('v1');",
            false,
        );
        initial.approved_sha256 = Some(initial.content_sha256.clone());
        let saved = service.upsert_script(initial).await.unwrap();
        assert_eq!(saved.owner_id, "hero_stem");
        assert!(saved.approved_sha256.is_none());
        assert!(!saved.is_approved());

        // `get_script` resolves both `.png` avatar and display name to the same record.
        let key_via_png =
            ScriptKey::new(ScriptScopeKind::Character, "hero_stem.png", "hud").unwrap();
        let fetched = service
            .get_script(&key_via_png)
            .await
            .unwrap()
            .expect("script should exist");
        assert_eq!(fetched.owner_id, "hero_stem");
        assert_eq!(fetched.content_sha256, saved.content_sha256);

        // Digest mismatch rejects approval and keeps `approved_sha256: None`.
        let mismatch = service
            .approve_script(&key_via_png, "0000000000000000")
            .await
            .expect_err("mismatched sha256 must fail");
        assert!(mismatch.to_string().contains("digest changed"));
        assert!(
            service
                .get_script(&key_via_png)
                .await
                .unwrap()
                .unwrap()
                .approved_sha256
                .is_none()
        );

        // Valid approval succeeds.
        let approved = service
            .approve_script(&key_via_png, &saved.content_sha256)
            .await
            .unwrap();
        assert!(approved.is_approved());
        assert_eq!(
            approved.approved_sha256.as_deref(),
            Some(saved.content_sha256.as_str())
        );

        // Metadata-only edit (same content) preserves existing approval.
        let mut meta_edit = approved.clone();
        meta_edit.name = "HUD Renamed".to_string();
        meta_edit.info = "Updated metadata".to_string();
        meta_edit.approved_sha256 = None;
        let after_meta = service.upsert_script(meta_edit).await.unwrap();
        assert_eq!(after_meta.name, "HUD Renamed");
        assert!(after_meta.is_approved());
        assert_eq!(
            after_meta.approved_sha256.as_deref(),
            Some(saved.content_sha256.as_str())
        );

        // Content edit resets `approved_sha256` even if caller attempts to smuggle the new digest.
        let mut content_edit = after_meta.clone();
        content_edit.content = "console.log('v2');".to_string();
        content_edit.approved_sha256 = Some(compute_script_sha256(&content_edit.content));
        let after_content = service.upsert_script(content_edit).await.unwrap();
        assert_eq!(
            after_content.content_sha256,
            compute_script_sha256("console.log('v2');")
        );
        assert!(after_content.approved_sha256.is_none());
        assert!(!after_content.is_approved());

        // Re-approve v2, then revoke approval and verify `get_script` reflects revocation.
        let reapproved = service
            .approve_script(&key_via_png, &after_content.content_sha256)
            .await
            .unwrap();
        assert!(reapproved.is_approved());
        let revoked = service.revoke_script_approval(&key_via_png).await.unwrap();
        assert!(revoked.approved_sha256.is_none());
        assert!(!revoked.is_approved());
        assert!(
            service
                .get_script(&key_via_png)
                .await
                .unwrap()
                .unwrap()
                .approved_sha256
                .is_none()
        );

        // Folder approval is strictly rejected even when expected_sha256 matches folder content_sha256.
        let folder = make_script(
            ScriptScopeKind::Character,
            "hero_stem",
            "fld-1",
            "My Folder",
            "",
            true,
        );
        let saved_folder = service.upsert_script(folder).await.unwrap();
        let folder_key = ScriptKey::new(ScriptScopeKind::Character, "hero_stem", "fld-1").unwrap();
        let folder_err = service
            .approve_script(&folder_key, &saved_folder.content_sha256)
            .await
            .expect_err("folder approval must be rejected");
        assert!(
            matches!(folder_err, ApplicationError::ValidationError(_)),
            "expected ValidationError, got: {folder_err}"
        );
        assert!(folder_err.to_string().contains("folder"));
    }

    #[tokio::test]
    async fn clear_scope_seed_state_controls_auto_seeding_and_reseeding() {
        let (service, script_repo, char_repo, preset_repo) = make_service();
        char_repo.insert(
            "aria",
            "Aria",
            json!({
                "tavern_helper": {
                    "scripts": [{
                        "type": "script",
                        "id": "card-script",
                        "name": "Card Helper",
                        "enabled": true,
                        "content": "console.log('card');"
                    }]
                }
            }),
        );
        preset_repo.insert_user(
            "StoryPreset",
            json!({
                "extensions": {
                    "tavern_helper": {
                        "scripts": [{
                            "type": "script",
                            "id": "preset-script",
                            "name": "Preset Helper",
                            "enabled": true,
                            "content": "console.log('preset');"
                        }]
                    }
                }
            }),
        );

        // Missing character asset returns empty and does NOT poison seed state.
        assert!(
            service
                .list_scope_scripts(ScriptScopeKind::Character, "missing_char")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !script_repo
                .is_scope_seeded(ScriptScopeKind::Character, "missing_char")
                .await
                .unwrap()
        );

        // First list auto-seeds embedded character scripts unapproved and marks scope seeded.
        let seeded = service
            .list_scope_scripts(ScriptScopeKind::Character, "aria.png")
            .await
            .unwrap();
        assert_eq!(seeded.len(), 1);
        assert_eq!(seeded[0].id, "card-script");
        assert!(seeded[0].approved_sha256.is_none());
        assert!(
            script_repo
                .is_scope_seeded(ScriptScopeKind::Character, "aria")
                .await
                .unwrap()
        );

        // Deleting the seeded script does NOT resurrect it on subsequent list calls.
        let key = ScriptKey::new(ScriptScopeKind::Character, "aria", "card-script").unwrap();
        assert_eq!(service.delete_script(&key).await.unwrap(), 1);
        assert!(
            service
                .list_scope_scripts(ScriptScopeKind::Character, "aria")
                .await
                .unwrap()
                .is_empty()
        );

        // Clearing seed state allows clean re-seeding from the character asset.
        service
            .clear_scope_seed_state(ScriptScopeKind::Character, "Aria")
            .await
            .unwrap();
        assert!(
            !script_repo
                .is_scope_seeded(ScriptScopeKind::Character, "aria")
                .await
                .unwrap()
        );
        let reseeded = service
            .list_scope_scripts(ScriptScopeKind::Character, "aria")
            .await
            .unwrap();
        assert_eq!(reseeded.len(), 1);
        assert_eq!(reseeded[0].id, "card-script");
        assert!(reseeded[0].approved_sha256.is_none());

        // Same lifecycle works for Preset scope.
        let preset_seeded = service
            .list_scope_scripts(ScriptScopeKind::Preset, "StoryPreset")
            .await
            .unwrap();
        assert_eq!(preset_seeded.len(), 1);
        assert_eq!(preset_seeded[0].id, "preset-script");
        let preset_key =
            ScriptKey::new(ScriptScopeKind::Preset, "StoryPreset", "preset-script").unwrap();
        service.delete_script(&preset_key).await.unwrap();
        assert!(
            service
                .list_scope_scripts(ScriptScopeKind::Preset, "StoryPreset")
                .await
                .unwrap()
                .is_empty()
        );
        service
            .clear_scope_seed_state(ScriptScopeKind::Preset, "StoryPreset")
            .await
            .unwrap();
        assert_eq!(
            service
                .list_scope_scripts(ScriptScopeKind::Preset, "StoryPreset")
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn composite_key_isolates_identical_ids_and_list_active_scripts_orders_scopes() {
        let (service, _, char_repo, _) = make_service();
        char_repo.insert("alice", "Alice", json!({}));
        char_repo.insert("bob", "Bob", json!({}));

        let g = service
            .upsert_script(make_script(
                ScriptScopeKind::Global,
                "",
                "shared-id",
                "Global Script",
                "console.log('global');",
                false,
            ))
            .await
            .unwrap();
        let p = service
            .upsert_script(make_script(
                ScriptScopeKind::Preset,
                "MainPreset",
                "shared-id",
                "Preset Script",
                "console.log('preset');",
                false,
            ))
            .await
            .unwrap();
        let c_alice = service
            .upsert_script(make_script(
                ScriptScopeKind::Character,
                "alice",
                "shared-id",
                "Alice Script",
                "console.log('alice');",
                false,
            ))
            .await
            .unwrap();
        let _c_bob = service
            .upsert_script(make_script(
                ScriptScopeKind::Character,
                "bob",
                "shared-id",
                "Bob Script",
                "console.log('bob');",
                false,
            ))
            .await
            .unwrap();

        // Approving Preset's `shared-id` must NOT approve Global's or Character's `shared-id`.
        let preset_key =
            ScriptKey::new(ScriptScopeKind::Preset, "MainPreset", "shared-id").unwrap();
        service
            .approve_script(&preset_key, &p.content_sha256)
            .await
            .unwrap();

        let global_key = ScriptKey::new(ScriptScopeKind::Global, "", "shared-id").unwrap();
        let alice_key = ScriptKey::new(ScriptScopeKind::Character, "alice", "shared-id").unwrap();
        let bob_key = ScriptKey::new(ScriptScopeKind::Character, "bob", "shared-id").unwrap();

        assert!(
            service
                .get_script(&preset_key)
                .await
                .unwrap()
                .unwrap()
                .is_approved()
        );
        assert!(
            !service
                .get_script(&global_key)
                .await
                .unwrap()
                .unwrap()
                .is_approved()
        );
        assert!(
            !service
                .get_script(&alice_key)
                .await
                .unwrap()
                .unwrap()
                .is_approved()
        );
        assert!(
            !service
                .get_script(&bob_key)
                .await
                .unwrap()
                .unwrap()
                .is_approved()
        );
        assert_ne!(g.content_sha256, c_alice.content_sha256);

        // `list_active_scripts` strictly orders `global -> preset -> character` and excludes other owners.
        let active = service
            .list_active_scripts(Some("MainPreset"), Some("Alice"))
            .await
            .unwrap();
        let summary: Vec<(ScriptScopeKind, &str, &str)> = active
            .iter()
            .map(|r| (r.scope_kind, r.owner_id.as_str(), r.name.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (ScriptScopeKind::Global, "", "Global Script"),
                (ScriptScopeKind::Preset, "MainPreset", "Preset Script"),
                (ScriptScopeKind::Character, "alice", "Alice Script"),
            ]
        );

        // Deleting Alice's script leaves Global, Preset, and Bob's scripts untouched.
        assert_eq!(service.delete_script(&alice_key).await.unwrap(), 1);
        assert!(service.get_script(&alice_key).await.unwrap().is_none());
        assert!(service.get_script(&global_key).await.unwrap().is_some());
        assert!(service.get_script(&preset_key).await.unwrap().is_some());
        assert!(service.get_script(&bob_key).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn export_scope_scripts_honors_all_four_export_with_combinations() {
        let (service, _, _, _) = make_service();
        let combinations = [
            ("s-tt", true, true, 0),
            ("s-ft", false, true, 1),
            ("s-tf", true, false, 2),
            ("s-ff", false, false, 3),
        ];

        for (id, export_data, export_button, order) in combinations {
            let mut rec = make_script(
                ScriptScopeKind::Preset,
                "ExportPreset",
                id,
                id,
                "console.log(1);",
                false,
            );
            rec.display_order = order;
            rec.button_enabled = true;
            rec.buttons = vec![ScriptButton {
                name: "Action".to_string(),
                visible: true,
            }];
            rec.data.insert("secret".to_string(), json!("val"));
            rec.export_with = ScriptExportPolicy {
                data: export_data,
                button: export_button,
            };
            service.upsert_script(rec).await.unwrap();
        }

        let exported = service
            .export_scope_scripts(ScriptScopeKind::Preset, "ExportPreset")
            .await
            .unwrap();
        let items = exported.as_array().expect("exported array");
        assert_eq!(items.len(), 4);

        // (data: true, button: true)
        assert_eq!(items[0]["id"], "s-tt");
        assert_eq!(items[0]["data"], json!({ "secret": "val" }));
        assert_eq!(items[0]["button"]["enabled"], json!(true));
        assert_eq!(items[0]["button"]["buttons"][0]["name"], "Action");

        // (data: false, button: true)
        assert_eq!(items[1]["id"], "s-ft");
        assert_eq!(items[1]["data"], json!({}));
        assert_eq!(items[1]["button"]["enabled"], json!(true));
        assert_eq!(items[1]["button"]["buttons"][0]["name"], "Action");

        // (data: true, button: false)
        assert_eq!(items[2]["id"], "s-tf");
        assert_eq!(items[2]["data"], json!({ "secret": "val" }));
        assert_eq!(items[2]["button"]["enabled"], json!(false));
        assert_eq!(items[2]["button"]["buttons"], json!([]));

        // (data: false, button: false)
        assert_eq!(items[3]["id"], "s-ff");
        assert_eq!(items[3]["data"], json!({}));
        assert_eq!(items[3]["button"]["enabled"], json!(false));
        assert_eq!(items[3]["button"]["buttons"], json!([]));
    }
}
