use async_trait::async_trait;
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde_json::{Number, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::fs;
use tokio::sync::RwLock;

use crate::file_system::{list_files_with_extension, write_json_file};
use tt_domain::errors::DomainError;
use tt_domain::models::group::Group;
use tt_ports::repositories::group_repository::GroupRepository;

/// File-based implementation of the GroupRepository
pub struct FileGroupRepository {
    /// Directory where group files are stored
    groups_dir: PathBuf,

    /// Directory where group chat files are stored
    group_chats_dir: PathBuf,

    /// Single-lock group cache (`None` means uninitialized / invalidated)
    cache: Arc<RwLock<Option<HashMap<String, Group>>>>,

    /// Monotonic invalidation counter preventing stale off-lock scans from repopulating after `clear_cache`
    generation: Arc<AtomicU64>,
}

impl FileGroupRepository {
    /// Create a new FileGroupRepository
    pub fn new(groups_dir: PathBuf, group_chats_dir: PathBuf) -> Self {
        Self {
            groups_dir,
            group_chats_dir,
            cache: Arc::new(RwLock::new(None)),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Format a timestamp as a human-readable date string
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

    /// Get the file path for a group
    fn get_group_file_path(&self, id: &str) -> PathBuf {
        self.groups_dir.join(format!("{}.json", id))
    }

    /// Scan group manifests and chat metadata off-lock in a single blocking pass (`O(G + C)`).
    async fn scan_groups_from_disk(&self) -> Result<HashMap<String, Group>, DomainError> {
        let groups_dir = self.groups_dir.clone();
        let group_chats_dir = self.group_chats_dir.clone();

        tokio::task::spawn_blocking(move || {
            tracing::debug!("Initializing group cache");

            std::fs::create_dir_all(&groups_dir).map_err(|e| {
                tracing::error!("Failed to create groups directory: {}", e);
                DomainError::InternalError(format!("Failed to create groups directory: {}", e))
            })?;

            std::fs::create_dir_all(&group_chats_dir).map_err(|e| {
                tracing::error!("Failed to create group chats directory: {}", e);
                DomainError::InternalError(format!("Failed to create group chats directory: {}", e))
            })?;

            let chat_metadata = collect_group_chat_metadata(&group_chats_dir)?;
            let mut groups = HashMap::new();

            let entries = std::fs::read_dir(&groups_dir).map_err(|e| {
                DomainError::InternalError(format!(
                    "Failed to read groups directory {:?}: {}",
                    groups_dir, e
                ))
            })?;

            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        tracing::error!("Failed to read group directory entry: {}", e);
                        continue;
                    }
                };
                let file_path = entry.path();
                if file_path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() {
                    continue;
                }

                match load_group_with_metadata_blocking(&file_path, &metadata, &chat_metadata) {
                    Ok(group) => {
                        groups.insert(group.id.clone(), group);
                    }
                    Err(e) => {
                        tracing::error!(
                            target: tt_contracts::observability::USER_VISIBLE_ERROR,
                            "Failed to load group from {:?}: {}",
                            file_path,
                            e
                        );
                    }
                }
            }

            tracing::debug!("Group cache initialized with {} groups", groups.len());
            Ok(groups)
        })
        .await
        .map_err(|e| DomainError::InternalError(format!("Group scan task failed: {}", e)))?
    }

    /// Populate cache off-lock if uninitialized, returning a consistent snapshot when concurrent invalidations occur.
    async fn load_or_populate_cache<T>(
        &self,
        read_fn: impl Fn(&HashMap<String, Group>) -> T,
    ) -> Result<T, DomainError> {
        {
            let guard = self.cache.read().await;
            if let Some(map) = guard.as_ref() {
                return Ok(read_fn(map));
            }
        }

        let observed_generation = self.generation.load(Ordering::Acquire);
        let scanned = self.scan_groups_from_disk().await?;

        let mut guard = self.cache.write().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(read_fn(existing));
        }

        let result = read_fn(&scanned);
        if self.generation.load(Ordering::Acquire) == observed_generation {
            *guard = Some(scanned);
        }
        Ok(result)
    }
}

fn collect_group_chat_metadata(
    group_chats_dir: &Path,
) -> Result<HashMap<String, (u64, i64)>, DomainError> {
    let entries = std::fs::read_dir(group_chats_dir).map_err(|e| {
        DomainError::InternalError(format!(
            "Failed to read group chats directory {:?}: {}",
            group_chats_dir, e
        ))
    })?;

    let mut chat_meta = HashMap::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        chat_meta.insert(stem.to_string(), (metadata.len(), modified_ms));
    }

    Ok(chat_meta)
}

fn load_group_with_metadata_blocking(
    file_path: &Path,
    metadata: &std::fs::Metadata,
    chat_metadata: &HashMap<String, (u64, i64)>,
) -> Result<Group, DomainError> {
    let bytes = std::fs::read(file_path).map_err(|e| {
        DomainError::InternalError(format!("Failed to read group file {:?}: {}", file_path, e))
    })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
        DomainError::InvalidData(format!("Invalid JSON in group file {:?}: {}", file_path, e))
    })?;
    let mut group = decode_group_manifest_compat(value, file_path)?;

    if let Ok(created) = metadata.created()
        && let Ok(timestamp) = created.duration_since(UNIX_EPOCH)
    {
        let timestamp_millis = timestamp.as_millis() as i64;
        group.date_added = Some(timestamp_millis);
        group.create_date = Some(FileGroupRepository::format_timestamp(timestamp_millis));
    }

    let mut chat_size: u64 = 0;
    let mut date_last_chat: i64 = 0;
    let mut seen_chats = HashSet::with_capacity(group.chats.len());

    for chat_id in &group.chats {
        if !seen_chats.insert(chat_id.as_str()) {
            continue;
        }
        if let Some(&(size, modified_ms)) = chat_metadata.get(chat_id) {
            chat_size += size;
            date_last_chat = date_last_chat.max(modified_ms);
        }
    }

    group.chat_size = Some(chat_size);
    group.date_last_chat = Some(date_last_chat);

    Ok(group)
}

fn decode_group_manifest_compat(mut value: Value, file_path: &Path) -> Result<Group, DomainError> {
    normalize_group_manifest_compat(&mut value, file_path)?;

    serde_json::from_value(value).map_err(|error| {
        tracing::error!(
            "Failed to decode group JSON from file {:?}: {}",
            file_path,
            error
        );
        DomainError::InvalidData(format!("Invalid group JSON: {}", error))
    })
}

fn normalize_group_manifest_compat(value: &mut Value, file_path: &Path) -> Result<(), DomainError> {
    let object = value.as_object_mut().ok_or_else(|| {
        DomainError::InvalidData(format!(
            "Group JSON root must be an object in '{}'",
            file_path.display()
        ))
    })?;

    normalize_group_id_field(object, file_path)?;
    normalize_activation_strategy_field(object, file_path)?;
    normalize_optional_timestamp_field(object, "date_added", file_path)?;
    normalize_optional_timestamp_field(object, "date_last_chat", file_path)?;

    Ok(())
}

/// Older SillyTavern versions saved `Date.now()` as a numeric group id.
fn normalize_group_id_field(
    object: &mut serde_json::Map<String, Value>,
    file_path: &Path,
) -> Result<(), DomainError> {
    let Some(value) = object.get("id").cloned() else {
        return Ok(());
    };

    match value {
        Value::String(_) => Ok(()),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            let normalized = number.to_string();
            warn_group_manifest_normalization(
                file_path,
                "id",
                &normalized,
                &format!("\"{normalized}\""),
            );
            object.insert("id".to_string(), Value::String(normalized));
            Ok(())
        }
        other => Err(invalid_group_manifest_field(
            file_path,
            "id",
            "a string or legacy integer",
            &other,
        )),
    }
}

fn normalize_activation_strategy_field(
    object: &mut serde_json::Map<String, Value>,
    file_path: &Path,
) -> Result<(), DomainError> {
    let Some(value) = object.get("activation_strategy").cloned() else {
        return Ok(());
    };

    match value {
        Value::Null => {
            warn_group_manifest_normalization(file_path, "activation_strategy", "null", "0");
            object.insert(
                "activation_strategy".to_string(),
                Value::Number(Number::from(0)),
            );
            Ok(())
        }
        Value::Bool(value) => {
            let normalized = if value { 1 } else { 0 };
            warn_group_manifest_normalization(
                file_path,
                "activation_strategy",
                if value { "true" } else { "false" },
                &normalized.to_string(),
            );
            object.insert(
                "activation_strategy".to_string(),
                Value::Number(Number::from(normalized)),
            );
            Ok(())
        }
        Value::Number(number) => {
            let value = number.as_i64().ok_or_else(|| {
                invalid_group_manifest_field(
                    file_path,
                    "activation_strategy",
                    "an i32 integer or legacy boolean",
                    &Value::Number(number.clone()),
                )
            })?;
            i32::try_from(value).map_err(|_| {
                DomainError::InvalidData(format!(
                    "Invalid group JSON in '{}': field 'activation_strategy' value {} is outside i32 range",
                    file_path.display(),
                    value
                ))
            })?;
            Ok(())
        }
        other => Err(invalid_group_manifest_field(
            file_path,
            "activation_strategy",
            "an i32 integer or legacy boolean",
            &other,
        )),
    }
}

fn normalize_optional_timestamp_field(
    object: &mut serde_json::Map<String, Value>,
    field: &'static str,
    file_path: &Path,
) -> Result<(), DomainError> {
    let Some(value) = object.get(field).cloned() else {
        return Ok(());
    };

    match value {
        Value::Null => Ok(()),
        Value::Number(number) if number.as_i64().is_some() => Ok(()),
        Value::Number(number) if number.as_u64().is_some() => {
            Err(DomainError::InvalidData(format!(
                "Invalid group JSON in '{}': field '{}' is outside i64 range",
                file_path.display(),
                field
            )))
        }
        Value::Number(number) => {
            let value = number.as_f64().ok_or_else(|| {
                invalid_group_manifest_field(
                    file_path,
                    field,
                    "an i64 timestamp, floating-point timestamp, or null",
                    &Value::Number(number.clone()),
                )
            })?;
            let normalized = truncate_timestamp_float(value, field, file_path)?;
            warn_group_manifest_normalization(
                file_path,
                field,
                &number.to_string(),
                &normalized.to_string(),
            );
            object.insert(field.to_string(), Value::Number(Number::from(normalized)));
            Ok(())
        }
        other => Err(invalid_group_manifest_field(
            file_path,
            field,
            "an i64 timestamp, floating-point timestamp, or null",
            &other,
        )),
    }
}

fn truncate_timestamp_float(value: f64, field: &str, file_path: &Path) -> Result<i64, DomainError> {
    let truncated = value.trunc();
    if !truncated.is_finite() || truncated < i64::MIN as f64 || truncated > i64::MAX as f64 {
        return Err(DomainError::InvalidData(format!(
            "Invalid group JSON in '{}': field '{}' value {} is outside i64 range",
            file_path.display(),
            field,
            value
        )));
    }

    Ok(truncated as i64)
}

fn warn_group_manifest_normalization(
    file_path: &Path,
    field: &str,
    original: &str,
    normalized: &str,
) {
    tracing::warn!(
        "Normalizing legacy group JSON field '{}' in {:?}: {} -> {}",
        field,
        file_path,
        original,
        normalized
    );
}

fn invalid_group_manifest_field(
    file_path: &Path,
    field: &str,
    expected: &str,
    actual: &Value,
) -> DomainError {
    DomainError::InvalidData(format!(
        "Invalid group JSON in '{}': field '{}' expected {}, got {}",
        file_path.display(),
        field,
        expected,
        json_value_type_name(actual)
    ))
}

fn json_value_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "floating-point number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[async_trait]
impl GroupRepository for FileGroupRepository {
    async fn get_all_groups(&self) -> Result<Vec<Group>, DomainError> {
        self.load_or_populate_cache(|cache| cache.values().cloned().collect())
            .await
    }

    async fn get_group(&self, id: &str) -> Result<Option<Group>, DomainError> {
        self.load_or_populate_cache(|cache| cache.get(id).cloned())
            .await
    }

    async fn create_group(&self, group: &Group) -> Result<Group, DomainError> {
        self.load_or_populate_cache(|_| ()).await?;

        let file_path = self.get_group_file_path(&group.id);
        let mut group_to_write = group.clone();
        group_to_write.date_added = None;
        group_to_write.create_date = None;
        group_to_write.chat_size = None;
        group_to_write.date_last_chat = None;
        write_json_file(&file_path, &group_to_write).await?;

        // Add metadata
        let mut group_with_metadata = group.clone();
        let now = SystemTime::now();
        if let Ok(timestamp) = now.duration_since(UNIX_EPOCH) {
            let timestamp_millis = timestamp.as_millis() as i64;
            group_with_metadata.date_added = Some(timestamp_millis);
            group_with_metadata.create_date = Some(Self::format_timestamp(timestamp_millis));
            group_with_metadata.chat_size = Some(0);
            group_with_metadata.date_last_chat = Some(timestamp_millis);
        }

        // Update cache if still initialized
        let mut cache = self.cache.write().await;
        if let Some(map) = cache.as_mut() {
            map.insert(group.id.clone(), group_with_metadata.clone());
        }

        Ok(group_with_metadata)
    }

    async fn update_group(&self, group: &Group) -> Result<Group, DomainError> {
        self.load_or_populate_cache(|_| ()).await?;

        let file_path = self.get_group_file_path(&group.id);

        // Check if the group exists
        if !file_path.exists() {
            return Err(DomainError::NotFound(format!(
                "Group not found: {}",
                group.id
            )));
        }

        let mut group_to_write = group.clone();
        group_to_write.date_added = None;
        group_to_write.create_date = None;
        group_to_write.chat_size = None;
        group_to_write.date_last_chat = None;
        write_json_file(&file_path, &group_to_write).await?;

        // Update cache with preserved metadata
        let mut cache = self.cache.write().await;
        let mut updated_group = group.clone();

        // Preserve metadata from cache if available
        if let Some(map) = cache.as_mut() {
            if let Some(cached_group) = map.get(&group.id) {
                updated_group.date_added = cached_group.date_added;
                updated_group.create_date = cached_group.create_date.clone();
                updated_group.chat_size = cached_group.chat_size;
                updated_group.date_last_chat = cached_group.date_last_chat;
            }
            map.insert(group.id.clone(), updated_group.clone());
        }

        Ok(updated_group)
    }

    async fn delete_group(&self, id: &str) -> Result<(), DomainError> {
        let group = self.get_group(id).await?;

        let file_path = self.get_group_file_path(id);

        // Check if the group exists
        if !file_path.exists() {
            return Err(DomainError::NotFound(format!("Group not found: {}", id)));
        }

        // Delete the group file
        fs::remove_file(&file_path).await.map_err(|e| {
            tracing::error!("Failed to delete group file {:?}: {}", file_path, e);
            DomainError::InternalError(format!("Failed to delete group file: {}", e))
        })?;

        // Delete associated chat files
        if let Some(group) = group {
            for chat_id in group.chats {
                let chat_file_path = self.group_chats_dir.join(format!("{}.jsonl", chat_id));
                if chat_file_path.exists() {
                    fs::remove_file(&chat_file_path).await.map_err(|e| {
                        tracing::error!(
                            "Failed to delete group chat file {:?}: {}",
                            chat_file_path,
                            e
                        );
                        DomainError::InternalError(format!(
                            "Failed to delete group chat file: {}",
                            e
                        ))
                    })?;
                }
            }
        }

        // Update cache
        let mut cache = self.cache.write().await;
        if let Some(map) = cache.as_mut() {
            map.remove(id);
        }

        Ok(())
    }

    async fn get_group_chat_paths(&self) -> Result<Vec<String>, DomainError> {
        let chat_files = list_files_with_extension(&self.group_chats_dir, "jsonl").await?;

        let paths: Vec<String> = chat_files
            .iter()
            .filter_map(|path| {
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(|s| s.to_string())
            })
            .collect();

        Ok(paths)
    }

    async fn clear_cache(&self) -> Result<(), DomainError> {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut cache = self.cache.write().await;
        *cache = None;

        tracing::debug!("Group cache cleared");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base_group_manifest() -> Value {
        json!({
            "id": "legacy-group",
            "name": "Legacy Group",
            "members": [],
            "disabled_members": [],
            "chat_id": "legacy-chat",
            "chats": ["legacy-chat"]
        })
    }

    fn decode_test_group(value: Value) -> Result<Group, DomainError> {
        decode_group_manifest_compat(value, Path::new("legacy-group.json"))
    }

    #[test]
    fn group_manifest_compat_accepts_legacy_activation_strategy_bool() {
        let mut false_manifest = base_group_manifest();
        false_manifest["activation_strategy"] = json!(false);
        let group = decode_test_group(false_manifest).expect("decode false activation strategy");
        assert_eq!(group.activation_strategy, 0);

        let mut true_manifest = base_group_manifest();
        true_manifest["activation_strategy"] = json!(true);
        let group = decode_test_group(true_manifest).expect("decode true activation strategy");
        assert_eq!(group.activation_strategy, 1);
    }

    #[test]
    fn group_manifest_compat_truncates_legacy_float_timestamps() {
        let mut manifest = base_group_manifest();
        manifest["date_added"] = json!(1_752_578_685_443.402_8_f64);
        manifest["date_last_chat"] = json!(1_752_578_685_999.987_5_f64);

        let group = decode_test_group(manifest).expect("decode legacy float timestamps");

        assert_eq!(group.date_added, Some(1_752_578_685_443));
        assert_eq!(group.date_last_chat, Some(1_752_578_685_999));
    }

    #[test]
    fn group_manifest_compat_preserves_unknown_fields() {
        let mut manifest = base_group_manifest();
        manifest["vendor_extra"] = json!({ "kept": true });

        let group = decode_test_group(manifest).expect("decode group with unknown field");

        assert_eq!(
            group.additional.get("vendor_extra"),
            Some(&json!({ "kept": true }))
        );
    }

    #[test]
    fn group_manifest_compat_rejects_unrelated_dirty_field() {
        let mut manifest = base_group_manifest();
        manifest["auto_mode_delay"] = json!(false);

        let error = decode_test_group(manifest).expect_err("dirty unrelated field must fail");

        assert!(error.to_string().contains("expected i32"));
    }

    #[test]
    fn group_manifest_compat_rejects_string_activation_strategy() {
        let mut manifest = base_group_manifest();
        manifest["activation_strategy"] = json!("0");

        let error = decode_test_group(manifest).expect_err("string activation strategy must fail");

        assert!(error.to_string().contains("activation_strategy"));
    }

    #[tokio::test]
    async fn group_repository_loads_and_rewrites_legacy_group_manifest() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let groups_dir = temp.path().join("groups");
        let group_chats_dir = temp.path().join("group chats");
        // `update_group` derives the file name from the id, so the file must be named after it.
        let group_path = groups_dir.join("1701046282175.json");

        tokio::fs::create_dir_all(&groups_dir)
            .await
            .expect("create groups dir");
        tokio::fs::create_dir_all(&group_chats_dir)
            .await
            .expect("create group chats dir");

        let mut manifest = base_group_manifest();
        manifest["id"] = json!(1_701_046_282_175_u64);
        manifest["activation_strategy"] = json!(false);
        manifest["date_added"] = json!(1_752_578_685_443.402_8_f64);
        manifest["date_last_chat"] = json!(1_752_578_685_999.987_5_f64);
        manifest["vendor_extra"] = json!("kept");
        tokio::fs::write(
            &group_path,
            serde_json::to_string_pretty(&manifest).expect("serialize manifest"),
        )
        .await
        .expect("write manifest");

        let repository = FileGroupRepository::new(groups_dir, group_chats_dir);
        let groups = repository.get_all_groups().await.expect("load groups");
        assert_eq!(groups.len(), 1);

        let mut group = groups.into_iter().next().expect("loaded group");
        assert_eq!(group.id, "1701046282175");
        assert_eq!(group.activation_strategy, 0);
        assert_eq!(group.additional.get("vendor_extra"), Some(&json!("kept")));

        group.name = "Renamed Group".to_string();
        repository
            .update_group(&group)
            .await
            .expect("rewrite group manifest");

        let persisted_raw = tokio::fs::read_to_string(&group_path)
            .await
            .expect("read persisted manifest");
        let persisted: Value =
            serde_json::from_str(&persisted_raw).expect("parse persisted manifest");

        assert_eq!(persisted["id"], json!("1701046282175"));
        assert_eq!(persisted["activation_strategy"], json!(0));
        assert_eq!(persisted["vendor_extra"], json!("kept"));
        assert!(persisted.get("date_added").is_none());
        assert!(persisted.get("date_last_chat").is_none());
    }

    #[tokio::test]
    async fn concurrent_get_all_groups_and_clear_cache_never_deadlocks() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let groups_dir = temp.path().join("groups");
        let group_chats_dir = temp.path().join("group chats");
        tokio::fs::create_dir_all(&groups_dir)
            .await
            .expect("create groups dir");
        tokio::fs::create_dir_all(&group_chats_dir)
            .await
            .expect("create group chats dir");

        let mut manifest = base_group_manifest();
        manifest["id"] = json!("group-1");
        tokio::fs::write(
            groups_dir.join("group-1.json"),
            serde_json::to_string(&manifest).expect("serialize"),
        )
        .await
        .expect("write group");
        tokio::fs::write(group_chats_dir.join("legacy-chat.jsonl"), "{\"chat\":1}\n")
            .await
            .expect("write chat");

        let repository = Arc::new(FileGroupRepository::new(groups_dir, group_chats_dir));
        let workers = 8;
        let barrier = Arc::new(tokio::sync::Barrier::new(workers));
        let mut handles = Vec::with_capacity(workers);

        for index in 0..workers {
            let repo = Arc::clone(&repository);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                for _ in 0..25 {
                    if index % 2 == 0 {
                        let groups = repo.get_all_groups().await.expect("list groups");
                        assert_eq!(groups.len(), 1);
                        assert_eq!(groups[0].chat_size, Some(11));
                    } else {
                        repo.clear_cache().await.expect("clear cache");
                    }
                }
            }));
        }

        for handle in handles {
            handle.await.expect("worker join");
        }
    }
}
