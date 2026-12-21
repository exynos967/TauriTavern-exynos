pub mod st_compat;

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::errors::DomainError;

pub use st_compat::{
    apply_exported_scripts_to_extensions, export_scripts_to_tavern_helper_value,
    extract_scripts_from_extensions,
};

/// Execution scope of a TavernHelper background script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScriptScopeKind {
    Global,
    Preset,
    Character,
}

impl ScriptScopeKind {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Preset => "preset",
            Self::Character => "character",
        }
    }

    pub fn parse_db_str(raw: &str) -> Result<Self, DomainError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" => Ok(Self::Global),
            "preset" => Ok(Self::Preset),
            "character" => Ok(Self::Character),
            other => Err(DomainError::InvalidData(format!(
                "Invalid script scope_kind `{other}`"
            ))),
        }
    }
}

/// Normalizes `owner_id` for a script scope (`Global` always uses empty string `""`).
pub fn normalize_script_owner(scope: ScriptScopeKind, owner_id: &str) -> String {
    if scope == ScriptScopeKind::Global {
        String::new()
    } else {
        owner_id.trim().to_string()
    }
}

/// Composite primary identity of a script instance: `(scope_kind, owner_id, id)`.
/// Prevents external script IDs from colliding across different characters or presets.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptKey {
    pub scope_kind: ScriptScopeKind,
    #[serde(default)]
    pub owner_id: String,
    pub id: String,
}

impl ScriptKey {
    pub fn new(
        scope_kind: ScriptScopeKind,
        owner_id: impl AsRef<str>,
        id: impl AsRef<str>,
    ) -> Result<Self, DomainError> {
        let trimmed_id = id.as_ref().trim();
        if trimmed_id.is_empty() {
            return Err(DomainError::InvalidData(
                "Script id must not be empty".to_string(),
            ));
        }
        let owner = normalize_script_owner(scope_kind, owner_id.as_ref());
        if scope_kind != ScriptScopeKind::Global && owner.is_empty() {
            return Err(DomainError::InvalidData(format!(
                "owner_id is required for `{}` script `{trimmed_id}`",
                scope_kind.as_db_str()
            )));
        }
        Ok(Self {
            scope_kind,
            owner_id: owner,
            id: trimmed_id.to_string(),
        })
    }

    /// Unambiguous canonical instance encoding (`JSON.stringify([scope, ownerId, id])`)
    /// so delimiter characters like `:` in `owner_id` or `id` can never collide across tuples.
    pub fn canonical_instance_key(&self) -> String {
        serde_json::to_string(&[
            self.scope_kind.as_db_str(),
            self.owner_id.as_str(),
            self.id.as_str(),
        ])
        .unwrap_or_else(|_| {
            format!(
                "{}:{}:{}",
                self.scope_kind.as_db_str(),
                self.owner_id,
                self.id
            )
        })
    }
}

/// One declarative button exposed by a script in the native Script Action Bar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptButton {
    pub name: String,
    #[serde(default = "default_true")]
    pub visible: bool,
}

/// Controls whether runtime `data` and `buttons` are included when exporting a card or preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptExportPolicy {
    #[serde(default = "default_true")]
    pub data: bool,
    #[serde(default = "default_true")]
    pub button: bool,
}

impl Default for ScriptExportPolicy {
    fn default() -> Self {
        Self {
            data: true,
            button: true,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Persisted background script or folder node stored in SQLite v7 `scripts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptRecord {
    pub id: String,
    pub scope_kind: ScriptScopeKind,
    #[serde(default)]
    pub owner_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub is_folder: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Computed effective enabled state accounting for all ancestor folders in the same scope.
    #[serde(default = "default_true")]
    pub effective_enabled: bool,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub content_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_sha256: Option<String>,
    #[serde(default)]
    pub info: String,
    #[serde(default = "default_true")]
    pub button_enabled: bool,
    #[serde(default)]
    pub buttons: Vec<ScriptButton>,
    #[serde(default)]
    pub data: Map<String, Value>,
    #[serde(default)]
    pub export_with: ScriptExportPolicy,
    #[serde(default)]
    pub display_order: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl ScriptRecord {
    pub fn key(&self) -> Result<ScriptKey, DomainError> {
        ScriptKey::new(self.scope_kind, &self.owner_id, &self.id)
    }

    /// Recomputes `content_sha256` from `content`.
    pub fn refresh_digest(&mut self) {
        self.content_sha256 = compute_script_sha256(&self.content);
    }

    /// Returns true strictly when `approved_sha256` matches the current `content_sha256`.
    pub fn is_approved(&self) -> bool {
        !self.content_sha256.is_empty()
            && self.approved_sha256.as_deref() == Some(self.content_sha256.as_str())
    }

    /// Returns true when the script is executable (not a folder, effectively enabled, and SHA-256 approved).
    pub fn is_runnable(&self) -> bool {
        !self.is_folder && self.enabled && self.effective_enabled && self.is_approved()
    }
}

/// Computes lowercase hex SHA-256 digest of script source code.
pub fn compute_script_sha256(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Validates folder/parent invariants for a complete script scope:
/// - non-empty unique `id` within `(scope, owner_id)`
/// - every `parent_id` references an existing folder in the same scope
/// - no self-parent or ancestor cycles
pub fn validate_script_tree(
    scope: ScriptScopeKind,
    owner_id: &str,
    records: &[ScriptRecord],
) -> Result<(), DomainError> {
    let normalized_owner = normalize_script_owner(scope, owner_id);
    if scope != ScriptScopeKind::Global && normalized_owner.is_empty() {
        return Err(DomainError::InvalidData(format!(
            "owner_id is required for script scope `{}`",
            scope.as_db_str()
        )));
    }
    let mut by_id: HashMap<&str, &ScriptRecord> = HashMap::with_capacity(records.len());
    for rec in records {
        let trimmed_id = rec.id.trim();
        if trimmed_id.is_empty() {
            return Err(DomainError::InvalidData(
                "Script id must not be empty".to_string(),
            ));
        }
        if by_id.insert(trimmed_id, rec).is_some() {
            return Err(DomainError::InvalidData(format!(
                "Duplicate script id `{trimmed_id}` in scope `{}:{}`",
                scope.as_db_str(),
                normalized_owner
            )));
        }
    }

    for rec in records {
        let Some(parent_id) = rec
            .parent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let parent = by_id.get(parent_id).ok_or_else(|| {
            DomainError::InvalidData(format!(
                "Script `{}` references missing parent folder `{parent_id}` in scope `{}:{}`",
                rec.id,
                scope.as_db_str(),
                normalized_owner
            ))
        })?;
        if !parent.is_folder {
            return Err(DomainError::InvalidData(format!(
                "Script `{}` parent `{parent_id}` is not a folder",
                rec.id
            )));
        }
        let mut visited = HashSet::new();
        visited.insert(rec.id.trim());
        let mut cursor = Some(parent_id);
        while let Some(curr) = cursor {
            if !visited.insert(curr) {
                return Err(DomainError::InvalidData(format!(
                    "Script folder cycle detected involving `{}`",
                    rec.id
                )));
            }
            cursor = by_id
                .get(curr)
                .and_then(|node| node.parent_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
        }
    }
    Ok(())
}

/// Computes `effective_enabled` for every script in a scope, requiring the script itself
/// AND every ancestor folder to have `enabled == true`.
pub fn populate_effective_enabled(records: &mut [ScriptRecord]) {
    let parent_and_enabled: HashMap<String, (Option<String>, bool)> = records
        .iter()
        .map(|r| {
            (
                r.id.clone(),
                (
                    r.parent_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    r.enabled,
                ),
            )
        })
        .collect();

    for rec in records.iter_mut() {
        if !rec.enabled {
            rec.effective_enabled = false;
            continue;
        }
        let mut effective = true;
        let mut visited = HashSet::new();
        visited.insert(rec.id.as_str());
        let mut cursor = rec
            .parent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        while let Some(pid) = cursor {
            if !visited.insert(pid) {
                effective = false;
                break;
            }
            match parent_and_enabled.get(pid) {
                Some((next_parent, parent_enabled)) => {
                    if !*parent_enabled {
                        effective = false;
                        break;
                    }
                    cursor = next_parent.as_deref();
                }
                None => {
                    cursor = None;
                }
            }
        }
        rec.effective_enabled = effective;
    }
}

/// Collects `root_id` and every descendant script/folder ID within the same scope.
pub fn collect_subtree_ids(records: &[ScriptRecord], root_id: &str) -> Vec<String> {
    let mut to_delete = HashSet::new();
    let mut frontier = vec![root_id.to_string()];
    while let Some(current) = frontier.pop() {
        if !to_delete.insert(current.clone()) {
            continue;
        }
        for rec in records {
            if rec.parent_id.as_deref() == Some(current.as_str()) {
                frontier.push(rec.id.clone());
            }
        }
    }
    let mut ids: Vec<String> = to_delete.into_iter().collect();
    ids.sort();
    ids
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn imports_object_tuple_and_legacy_scripts_unapproved_and_exports_respecting_export_with() {
        let tuple_ext: Map<String, Value> = serde_json::from_value(json!({
            "tavern_helper": [
                ["scripts", [
                    {
                        "type": "folder",
                        "id": "fld-1",
                        "name": "MVU Suite",
                        "scripts": [
                            {
                                "type": "script",
                                "id": "mvu-main",
                                "name": "MVU Engine",
                                "enabled": true,
                                "content": "eventOn('message_received', () => {});",
                                "button": {
                                    "enabled": true,
                                    "buttons": [{ "name": "Recalc", "visible": true }]
                                },
                                "data": { "secretToken": "do-not-export" },
                                "export_with": { "data": false, "button": true }
                            },
                            {
                                "type": "script",
                                "id": "mvu-private-btn",
                                "name": "Private Buttons",
                                "enabled": true,
                                "content": "console.log('hi');",
                                "button": {
                                    "enabled": true,
                                    "buttons": [{ "name": "Debug", "visible": true }]
                                },
                                "data": { "keep": 42 },
                                "export_with": { "data": true, "button": false }
                            }
                        ]
                    }
                ]]
            ]
        }))
        .unwrap();

        let records =
            extract_scripts_from_extensions(&tuple_ext, ScriptScopeKind::Character, "Hero", 100);
        assert_eq!(records.len(), 3);
        assert!(records[0].is_folder);
        assert_eq!(records[1].parent_id.as_deref(), Some("fld-1"));
        assert!(records[1].approved_sha256.is_none());
        assert!(!records[1].is_runnable());

        let exported = export_scripts_to_tavern_helper_value(&records);
        let folder = &exported.as_array().unwrap()[0];
        let children = folder["scripts"].as_array().unwrap();
        assert_eq!(children[0]["data"], json!({}));
        assert_eq!(children[0]["button"]["buttons"][0]["name"], "Recalc");
        assert_eq!(children[1]["data"], json!({ "keep": 42 }));
        assert_eq!(children[1]["button"]["enabled"], json!(false));
        assert_eq!(children[1]["button"]["buttons"], json!([]));
    }

    #[test]
    fn disabled_parent_folder_disables_child_effective_enabled_and_rejects_cycles() {
        let mut records = vec![
            ScriptRecord {
                id: "folder-a".into(),
                scope_kind: ScriptScopeKind::Character,
                owner_id: "Hero".into(),
                parent_id: None,
                is_folder: true,
                name: "Folder A".into(),
                enabled: false,
                effective_enabled: true,
                content: String::new(),
                content_sha256: compute_script_sha256(""),
                approved_sha256: None,
                info: String::new(),
                button_enabled: false,
                buttons: Vec::new(),
                data: Map::new(),
                export_with: ScriptExportPolicy::default(),
                display_order: 0,
                updated_at_ms: 1,
            },
            ScriptRecord {
                id: "child-1".into(),
                scope_kind: ScriptScopeKind::Character,
                owner_id: "Hero".into(),
                parent_id: Some("folder-a".into()),
                is_folder: false,
                name: "Child".into(),
                enabled: true,
                effective_enabled: true,
                content: "1".into(),
                content_sha256: compute_script_sha256("1"),
                approved_sha256: Some(compute_script_sha256("1")),
                info: String::new(),
                button_enabled: true,
                buttons: Vec::new(),
                data: Map::new(),
                export_with: ScriptExportPolicy::default(),
                display_order: 1,
                updated_at_ms: 1,
            },
        ];
        validate_script_tree(ScriptScopeKind::Character, "Hero", &records).unwrap();
        populate_effective_enabled(&mut records);
        assert!(!records[1].effective_enabled);
        assert!(!records[1].is_runnable());
        assert_eq!(
            collect_subtree_ids(&records, "folder-a"),
            vec!["child-1".to_string(), "folder-a".to_string()]
        );

        records[0].parent_id = Some("child-1".into());
        assert!(validate_script_tree(ScriptScopeKind::Character, "Hero", &records).is_err());
    }

    #[test]
    fn canonical_instance_key_distinguishes_delimiter_bearing_tuples() {
        let key_a = ScriptKey::new(ScriptScopeKind::Preset, "A:B", "C").unwrap();
        let key_b = ScriptKey::new(ScriptScopeKind::Preset, "A", "B:C").unwrap();
        assert_ne!(
            key_a.canonical_instance_key(),
            key_b.canonical_instance_key()
        );

        let key_quote_a = ScriptKey::new(ScriptScopeKind::Character, r#"a","b"#, "c").unwrap();
        let key_quote_b = ScriptKey::new(ScriptScopeKind::Character, "a", r#"b","c"#).unwrap();
        assert_ne!(
            key_quote_a.canonical_instance_key(),
            key_quote_b.canonical_instance_key()
        );

        let key_global = ScriptKey::new(ScriptScopeKind::Global, "ignored", "shared").unwrap();
        let key_preset = ScriptKey::new(ScriptScopeKind::Preset, "p", "shared").unwrap();
        assert_eq!(key_global.owner_id, "");
        assert_ne!(
            key_global.canonical_instance_key(),
            key_preset.canonical_instance_key()
        );
    }
}
