use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use serde_json::Value;
use tt_domain::errors::DomainError;
use tt_domain::models::agent::AgentChatRef;
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;

use crate::errors::ApplicationError;
use crate::services::chat_payload_loader::load_chat_header_and_messages;

const MAX_TRACKED_HOST_SCOPE_REVISIONS: usize = 4_096;

#[derive(Debug)]
struct HostRevisionTable {
    global_clock: u64,
    evicted_floor: u64,
    scopes: HashMap<String, u64>,
}

/// Observer notified when a backend-owned chat projection write advances SQLite `chats.revision`
/// inside a multi-phase operation whose later phase fails (or on idempotent recovery paths where
/// the primary RPC result does not otherwise surface the revision).
pub type ChatProjectionRevisionObserver = Arc<dyn Fn(AgentChatRef, i64) + Send + Sync>;

/// Instance-scoped coordinator owning per-scope async mutexes and the monotonic host variable
/// revision clock across `PromptTemplateService`, `ContextCompilerService`, `TavernHelperService`,
/// `CharacterService`, `ScriptService`, and `ChatCommitService`.
///
/// Replaces process-global static lock/revision state so distinct runtimes and parallel test
/// harnesses maintain completely isolated lock tables and revision clocks.
pub struct HostVariableScopeCoordinator {
    revision_table: Mutex<HostRevisionTable>,
    scope_locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    chat_projection_revision_observer: Option<ChatProjectionRevisionObserver>,
}

impl std::fmt::Debug for HostVariableScopeCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostVariableScopeCoordinator")
            .field("revision_table", &self.revision_table)
            .field("scope_locks", &self.scope_locks)
            .field(
                "has_chat_projection_revision_observer",
                &self.chat_projection_revision_observer.is_some(),
            )
            .finish()
    }
}

impl Default for HostVariableScopeCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl HostVariableScopeCoordinator {
    pub fn new() -> Self {
        Self {
            revision_table: Mutex::new(HostRevisionTable {
                global_clock: 1,
                evicted_floor: 1,
                scopes: HashMap::new(),
            }),
            scope_locks: Mutex::new(HashMap::new()),
            chat_projection_revision_observer: None,
        }
    }

    pub fn with_chat_projection_revision_observer(
        mut self,
        observer: ChatProjectionRevisionObserver,
    ) -> Self {
        self.chat_projection_revision_observer = Some(observer);
        self
    }

    pub fn notify_chat_projection_revision(&self, chat_ref: &AgentChatRef, chat_revision: i64) {
        if chat_revision >= 1
            && let Some(observer) = &self.chat_projection_revision_observer
        {
            observer(chat_ref.clone(), chat_revision);
        }
    }

    /// Acquires the reclaimable per-scope async mutex for a single variable scope key,
    /// serializing cross-service read-modify-write commits across `TavernHelperService`,
    /// `PromptTemplateService`, and `ContextCompilerService` (P1-R3-04, P1-R4-06).
    pub async fn lock_scope(&self, scope_key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut map = self
                .scope_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if map.len() > 64 {
                map.retain(|_, weak| weak.strong_count() > 0);
            }
            if let Some(existing) = map.get(scope_key).and_then(Weak::upgrade) {
                existing
            } else {
                let created = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(scope_key.to_string(), Arc::downgrade(&created));
                created
            }
        };
        mutex.lock_owned().await
    }

    /// Acquires per-scope async mutexes in deterministic ascending canonical order (deadlock-free)
    /// for multi-scope commits (P1-R3-04).
    pub async fn lock_scopes(&self, keys: &[String]) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
        let mut unique: Vec<String> = keys
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        unique.sort();
        unique.dedup();
        let mut guards = Vec::with_capacity(unique.len());
        for key in unique {
            guards.push(self.lock_scope(&key).await);
        }
        guards
    }

    /// Advances and returns the monotonic variable revision counter without recording a
    /// specific scope key (e.g. structural chat mutation advancing snapshot revisions).
    pub fn next_variable_revision(&self) -> u64 {
        let mut table = self
            .revision_table
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.global_clock = table.global_clock.saturating_add(1);
        table.global_clock
    }

    /// Reads the current monotonic host variable revision counter without advancing it.
    pub fn current_variable_revision(&self) -> u64 {
        let table = self
            .revision_table
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.global_clock
    }

    /// Reads the last committed monotonic revision for a specific variable scope key.
    pub fn current_scope_revision(&self, scope_key: &str) -> u64 {
        let table = self
            .revision_table
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table
            .scopes
            .get(scope_key)
            .copied()
            .unwrap_or(table.evicted_floor)
    }

    /// Atomically increments the global monotonic revision clock AND records it for `scope_key`
    /// under a single mutex, bounding map growth with a monotonic `evicted_floor` watermark
    /// (P1-R3-04, P2-R3-03).
    pub fn advance_scope_revision(&self, scope_key: &str) -> u64 {
        let mut table = self
            .revision_table
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.global_clock = table.global_clock.saturating_add(1);
        let next = table.global_clock;
        table.scopes.insert(scope_key.to_string(), next);
        if table.scopes.len() > MAX_TRACKED_HOST_SCOPE_REVISIONS {
            let mut entries: Vec<(String, u64)> =
                table.scopes.iter().map(|(k, v)| (k.clone(), *v)).collect();
            entries.sort_by_key(|(_, rev)| *rev);
            let evict_count = entries.len() / 2;
            let mut max_evicted = table.evicted_floor;
            for (evicted_key, evicted_rev) in entries.into_iter().take(evict_count) {
                table.scopes.remove(&evicted_key);
                max_evicted = max_evicted.max(evicted_rev);
            }
            table.evicted_floor = max_evicted;
        }
        next
    }
}

/// Canonical lock keys ordered strictly
/// `0_chat < 1_global < 2_character < 3_preset < 4_script < 5_extension < chat_locator`
/// so multi-scope acquisitions across `TavernHelperService`, `PromptTemplateService`,
/// `ContextCompilerService`, and `CompiledTurnCoordinator` are globally deadlock-free (P1-R4-06).
pub fn chat_scope_lock_key(chat_key: &str) -> String {
    format!("0_chat:{}", chat_key.trim())
}

pub fn global_scope_lock_key() -> String {
    "1_global".to_string()
}

pub fn character_scope_lock_key(stem: &str) -> String {
    format!("2_character:{}", stem.trim())
}

pub fn preset_scope_lock_key(preset: &str) -> String {
    format!("3_preset:{}", preset.trim())
}

pub fn script_scope_lock_key(instance_key: &str) -> String {
    format!("4_script:{}", instance_key.trim())
}

pub fn extension_scope_lock_key(extension_id: &str) -> String {
    format!("5_extension:{}", extension_id.trim())
}

pub fn chat_locator_lock_key(character_id: &str, file_name: &str) -> String {
    format!("chat_locator:{}:{}", character_id.trim(), file_name.trim())
}

/// Resolves the single authoritative chat identity used across all services for scope locks
/// (`0_chat:{key}`) and host revision keys (`chat:{key}`, `message:{key}:...`), ensuring
/// callers that omit `stable_chat_id` resolve to the EXACT same identity as `prepare_generate`
/// and `compile_chat_context` (`chat_metadata.integrity` for character chats, raw `chat_id`
/// for group chats) (P1-R5-05, P1-R7-04).
///
/// Propagates transient storage errors fail-fast and refuses to fabricate fallback workspace
/// keys when a character chat lacks `chat_metadata.integrity`.
pub async fn resolve_authoritative_chat_scope_key(
    chat_ref: &AgentChatRef,
    explicit_stable_chat_id: Option<&str>,
    chat_repository: &dyn ChatRepository,
    group_chat_repository: &dyn GroupChatRepository,
) -> Result<String, ApplicationError> {
    if let Some(stable) = explicit_stable_chat_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(stable.to_string());
    }
    match chat_ref {
        AgentChatRef::Group { chat_id } => {
            let trimmed = chat_id.trim();
            if trimmed.is_empty() {
                return Err(ApplicationError::ValidationError(
                    "Group chatRef.chatId is required".to_string(),
                ));
            }
            Ok(trimmed.to_string())
        }
        AgentChatRef::Character {
            character_id,
            file_name,
        } => {
            let (header, _) =
                load_chat_header_and_messages(chat_ref, chat_repository, group_chat_repository)
                    .await?;
            header
                .as_ref()
                .and_then(|h| h.pointer("/chat_metadata/integrity"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "Character chat `{character_id}/{file_name}` is missing chat_metadata.integrity; pass stableChatId or initialize chat header integrity"
                    ))
                })
        }
    }
}

/// Resolves the canonical OpenAI preset name using the EXACT same precedence and fail-fast error
/// semantics as `ContextCompilerService::load_preset_document`:
/// 1. `inline_preset.name` (when inline preset is supplied)
/// 2. explicit `preset_name`
/// 3. user settings `oai_settings.preset_settings_openai` (propagates storage & schema type errors!)
/// 4. `"Default"` ONLY when genuinely unset or `NotFound` and `fallback_default` is true (P1-R5-05, P1-R7-06).
pub async fn resolve_canonical_openai_preset_name(
    settings_repository: Option<&dyn SettingsRepository>,
    explicit_preset_name: Option<&str>,
    inline_preset: Option<&Value>,
    fallback_default: bool,
) -> Result<Option<String>, ApplicationError> {
    if let Some(inline) = inline_preset {
        if let Some(name) = inline
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(Some(name.to_string()));
        }
        return Ok(explicit_preset_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| Some("Default".to_string())));
    }
    if let Some(explicit) = explicit_preset_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(explicit.to_string()));
    }
    if let Some(repo) = settings_repository {
        let stored = match repo.load_user_settings().await {
            Ok(stored) => stored,
            Err(DomainError::NotFound(_)) => {
                return Ok(fallback_default.then(|| "Default".to_string()));
            }
            Err(err) => {
                return Err(ApplicationError::InternalError(format!(
                    "context_compiler.settings_load_failed: failed to load user settings for active OpenAI preset: {err}"
                )));
            }
        };
        let active = stored
            .settings
            .get::<String>(&["oai_settings", "preset_settings_openai"])
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_active_preset_setting: invalid `oai_settings.preset_settings_openai`: {err}"
                ))
            })?;
        if let Some(trimmed) = active.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(Some(trimmed.to_string()));
        }
    }
    Ok(fallback_default.then(|| "Default".to_string()))
}

/// Validates and resolves an untrusted character identifier (storage stem, `<stem>.png`, or
/// unique registered display name) strictly against the registered characters repository.
/// Rejects path separators, `..`, and control characters to prevent directory traversal.
pub async fn resolve_registered_character_stem(
    character_repository: &dyn CharacterRepository,
    raw: &str,
) -> Result<Option<String>, ApplicationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.chars().any(char::is_control)
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid character identifier: `{trimmed}`"
        )));
    }
    let candidate_stem = trimmed
        .strip_suffix(".png")
        .or_else(|| trimmed.strip_suffix(".PNG"))
        .unwrap_or(trimmed);
    if candidate_stem.is_empty()
        || candidate_stem == "."
        || candidate_stem == ".."
        || !tt_contracts::client_asset_paths::validate_path_segment(candidate_stem)
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid character storage segment: `{trimmed}`"
        )));
    }

    let avatars = character_repository.list_avatar_filenames().await?;
    let expected_png = format!("{candidate_stem}.png");
    if let Some(exact) = avatars
        .iter()
        .find(|avatar| avatar.as_str() == expected_png.as_str())
    {
        return Ok(Some(
            exact
                .strip_suffix(".png")
                .or_else(|| exact.strip_suffix(".PNG"))
                .unwrap_or(exact)
                .to_string(),
        ));
    }

    // Fallback: match by unique registered display name so callers passing `name2` still resolve
    // cleanly without risking cross-character miswrites on duplicate display names.
    let all = character_repository.find_all(true).await?;
    let mut matches: Vec<String> = all
        .into_iter()
        .filter(|ch| ch.name == trimmed)
        .filter_map(|ch| {
            let stem = ch
                .avatar
                .strip_suffix(".png")
                .or_else(|| ch.avatar.strip_suffix(".PNG"))
                .unwrap_or(&ch.avatar);
            (!stem.is_empty()).then(|| stem.to_string())
        })
        .collect();
    if matches.len() == 1 {
        return Ok(matches.pop());
    }
    if matches.len() > 1 {
        return Err(ApplicationError::ValidationError(format!(
            "Character display name `{trimmed}` is ambiguous across {} characters; pass stable avatar/characterId instead",
            matches.len()
        )));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn distinct_coordinators_isolate_revision_clocks_and_scope_locks() {
        let coord_a = HostVariableScopeCoordinator::new();
        let coord_b = HostVariableScopeCoordinator::new();

        assert_eq!(coord_a.current_variable_revision(), 1);
        assert_eq!(coord_b.current_variable_revision(), 1);

        let rev_a1 = coord_a.advance_scope_revision("chat:shared-id");
        let rev_a2 = coord_a.next_variable_revision();
        assert_eq!(rev_a1, 2);
        assert_eq!(rev_a2, 3);
        assert_eq!(coord_a.current_scope_revision("chat:shared-id"), 2);

        // Coordinator B must remain completely untouched by A's revision advances.
        assert_eq!(coord_b.current_variable_revision(), 1);
        assert_eq!(coord_b.current_scope_revision("chat:shared-id"), 1);

        // Holding a lock on Coordinator A must NOT block acquiring the same key on Coordinator B.
        let lock_key = chat_scope_lock_key("shared-id");
        let _guard_a = coord_a.lock_scope(&lock_key).await;
        let guard_b =
            tokio::time::timeout(Duration::from_millis(200), coord_b.lock_scope(&lock_key))
                .await
                .expect("coordinator B lock must not be blocked by coordinator A");
        drop(guard_b);
    }

    #[tokio::test]
    async fn lock_scopes_deduplicates_and_orders_canonically_without_deadlock() {
        let coord = Arc::new(HostVariableScopeCoordinator::new());

        // Duplicates, whitespace, and empty strings are normalized and deduplicated.
        let guards = coord
            .lock_scopes(&[
                preset_scope_lock_key("Default"),
                "   ".to_string(),
                chat_scope_lock_key("chat-1"),
                format!(" {} ", chat_scope_lock_key("chat-1")),
                global_scope_lock_key(),
                character_scope_lock_key("Alice"),
            ])
            .await;
        assert_eq!(guards.len(), 4);
        drop(guards);

        // Concurrent tasks requesting overlapping scopes in reversed order never deadlock.
        let mut handles = Vec::new();
        for i in 0..16 {
            let c = Arc::clone(&coord);
            handles.push(tokio::spawn(async move {
                let keys = if i % 2 == 0 {
                    vec![
                        chat_locator_lock_key("Alice", "chat.jsonl"),
                        extension_scope_lock_key("ext-1"),
                        script_scope_lock_key("global::s1"),
                        preset_scope_lock_key("Default"),
                        character_scope_lock_key("Alice"),
                        global_scope_lock_key(),
                        chat_scope_lock_key("chat-1"),
                    ]
                } else {
                    vec![
                        chat_scope_lock_key("chat-1"),
                        global_scope_lock_key(),
                        character_scope_lock_key("Alice"),
                        preset_scope_lock_key("Default"),
                        script_scope_lock_key("global::s1"),
                        extension_scope_lock_key("ext-1"),
                        chat_locator_lock_key("Alice", "chat.jsonl"),
                    ]
                };
                let _guards = c.lock_scopes(&keys).await;
                tokio::task::yield_now().await;
            }));
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            for handle in handles {
                handle.await.expect("lock task panicked");
            }
        })
        .await
        .expect("canonical lock ordering must never deadlock");
    }

    #[test]
    fn advance_scope_revision_evicts_with_monotonic_floor() {
        let coord = HostVariableScopeCoordinator::new();
        for i in 0..=(MAX_TRACKED_HOST_SCOPE_REVISIONS + 10) {
            coord.advance_scope_revision(&format!("chat:k{i}"));
        }
        // Evicted oldest keys report at least the eviction watermark (never falling back to 1).
        let oldest_rev = coord.current_scope_revision("chat:k0");
        assert!(
            oldest_rev > 1,
            "evicted floor must advance past initial clock"
        );
        let newest_rev = coord
            .current_scope_revision(&format!("chat:k{}", MAX_TRACKED_HOST_SCOPE_REVISIONS + 10));
        assert!(newest_rev > oldest_rev);
    }
}
