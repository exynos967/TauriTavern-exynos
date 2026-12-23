use std::collections::HashSet;

use serde_json::{Value, json};
use tt_contracts::tavern_helper::{
    TavernCharLorebooksDto, TavernChatContextDto, TavernChatWorldbookEnsureResultDto,
    TavernChatWorldbookRebindResultDto, TavernGlobalWorldbooksRebindResultDto,
    TavernLorebookEntryFilterDto, TavernLorebookEntryInputDto,
};
use tt_domain::json_document::JsonDocument;
use tt_domain::models::world_info::WorldEntry;
use tt_ports::repositories::world_info_repository::WorldBookReplaceMode;

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::{
    character_scope_lock_key, chat_scope_lock_key, global_scope_lock_key,
    read_global_worldbooks_from_settings,
};

use super::{TavernHelperService, require_chat_ref};

impl TavernHelperService {
    // =========================================================================
    // 2. WorldInfo / Lorebook Single-Entry Lossless CRUD & Bindings
    // =========================================================================

    pub async fn get_lorebook_names(&self) -> Result<Vec<String>, ApplicationError> {
        let books = self.world_info_engine.list_books().await?;
        Ok(books.into_iter().map(|b| b.name).collect())
    }

    pub async fn get_char_lorebooks(
        &self,
        character_name: &str,
    ) -> Result<TavernCharLorebooksDto, ApplicationError> {
        let lookup = self.resolve_trusted_character_stem(character_name).await?;
        let character = self
            .character_repository
            .find_shared_by_name(&lookup)
            .await?;
        let primary = {
            let world = character.data.extensions.world().trim();
            (!world.is_empty()).then(|| world.to_string())
        };
        let additional = character
            .data
            .extensions
            .get("extra_books")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok(TavernCharLorebooksDto {
            primary,
            additional,
        })
    }

    pub async fn get_lorebook_entries(
        &self,
        book: &str,
        filter: Option<&TavernLorebookEntryFilterDto>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let mut entries = self.world_info_engine.list_entries(book).await?;
        if let Some(f) = filter {
            if let Some(uids) = &f.uids {
                entries.retain(|e| uids.contains(&e.uid));
            }
            if let Some(needle) = f.comment_contains.as_deref().filter(|s| !s.is_empty()) {
                let lower = needle.to_ascii_lowercase();
                entries.retain(|e| e.comment.to_ascii_lowercase().contains(&lower));
            }
            if f.enabled_only == Some(true) {
                entries.retain(|e| !e.disabled);
            }
        }
        Ok(entries)
    }

    pub async fn set_lorebook_entries(
        &self,
        book: &str,
        entries: Vec<TavernLorebookEntryInputDto>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut updated = Vec::with_capacity(entries.len());
        for input in entries {
            let uid = input.uid.ok_or_else(|| {
                ApplicationError::ValidationError(
                    "setLorebookEntries requires each entry to specify an integer uid".to_string(),
                )
            })?;
            let mut entry = match self.world_info_engine.get_entry(book, uid).await {
                Ok(Some(existing)) => existing,
                Ok(None) | Err(ApplicationError::NotFound(_)) => {
                    WorldEntry::new_default(book, uid, now_ms)
                }
                Err(err) => return Err(err),
            };
            let preserved_key = entry.entry_key.clone();
            input.apply_to(&mut entry);
            entry.book_name = book.to_string();
            entry.uid = uid;
            if !preserved_key.trim().is_empty() {
                entry.entry_key = preserved_key;
            } else if entry.entry_key.trim().is_empty() {
                entry.entry_key = uid.to_string();
            }
            entry.updated_at_ms = now_ms;
            updated.push(self.world_info_engine.upsert_entry(book, entry).await?);
        }
        Ok(updated)
    }

    pub async fn create_lorebook_entries(
        &self,
        book: &str,
        entries: Vec<TavernLorebookEntryInputDto>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let existing = match self.world_info_engine.list_entries(book).await {
            Ok(list) => list,
            Err(ApplicationError::NotFound(_)) => Vec::new(),
            Err(err) => return Err(err),
        };
        let mut used_uids: HashSet<i64> = existing.iter().map(|e| e.uid).collect();
        let mut next_uid = existing
            .iter()
            .map(|e| e.uid)
            .max()
            .map_or(0, |max_uid| max_uid + 1);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut created = Vec::with_capacity(entries.len());
        for input in entries {
            let uid = match input.uid {
                Some(candidate) if candidate >= 0 && !used_uids.contains(&candidate) => {
                    next_uid = next_uid.max(candidate + 1);
                    candidate
                }
                _ => {
                    while used_uids.contains(&next_uid) {
                        next_uid += 1;
                    }
                    let assigned = next_uid;
                    next_uid += 1;
                    assigned
                }
            };
            used_uids.insert(uid);
            let mut entry = WorldEntry::new_default(book, uid, now_ms);
            input.apply_to(&mut entry);
            entry.book_name = book.to_string();
            entry.uid = uid;
            if entry.entry_key.trim().is_empty() {
                entry.entry_key = uid.to_string();
            }
            entry.updated_at_ms = now_ms;
            created.push(self.world_info_engine.upsert_entry(book, entry).await?);
        }
        Ok(created)
    }

    pub async fn delete_lorebook_entries(
        &self,
        book: &str,
        uids: Vec<i64>,
    ) -> Result<usize, ApplicationError> {
        self.world_info_engine.delete_entries(book, &uids).await
    }

    pub async fn get_global_worldbook_names(&self) -> Result<Vec<String>, ApplicationError> {
        match self.settings_repository.load_user_settings().await {
            Ok(stored) => Ok(read_global_worldbooks_from_settings(&stored.settings)),
            Err(tt_domain::errors::DomainError::NotFound(_)) => {
                if let Some(raw) = self
                    .settings_repository
                    .load_native_json("tavern_global_worldbooks")
                    .await?
                {
                    return serde_json::from_str::<Vec<String>>(&raw).map_err(|err| {
                        ApplicationError::InternalError(format!(
                            "Invalid stored tavern_global_worldbooks JSON: {err}"
                        ))
                    });
                }
                Ok(Vec::new())
            }
            Err(err) => Err(ApplicationError::from(err)),
        }
    }

    pub async fn rebind_global_worldbooks(
        &self,
        names: Vec<String>,
    ) -> Result<TavernGlobalWorldbooksRebindResultDto, ApplicationError> {
        let _guard = self
            .host_scope_coordinator
            .lock_scope(&global_scope_lock_key())
            .await;
        let mut deduped = Vec::with_capacity(names.len());
        for raw in names {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !deduped.iter().any(|existing| existing == trimmed) {
                deduped.push(trimmed.to_string());
            }
        }
        // Single-tx atomic update of `world_info_settings.world_info.globalSelect` inside SQLite
        // settings returning authoritative `SettingsRevisionTransition` (P1-R2-02/03, P1-R3-08).
        match self
            .settings_repository
            .update_global_worldbooks(deduped.clone())
            .await
        {
            Ok((saved, transition)) => Ok(TavernGlobalWorldbooksRebindResultDto {
                names: saved,
                settings_revision_transition: Some(transition),
            }),
            Err(tt_domain::errors::DomainError::NotFound(_)) => {
                let encoded = serde_json::to_string(&deduped).map_err(|err| {
                    ApplicationError::InternalError(format!(
                        "Failed to serialize global worldbooks: {err}"
                    ))
                })?;
                self.settings_repository
                    .save_native_json("tavern_global_worldbooks", &encoded)
                    .await?;
                Ok(TavernGlobalWorldbooksRebindResultDto {
                    names: deduped,
                    settings_revision_transition: None,
                })
            }
            Err(err) => Err(ApplicationError::from(err)),
        }
    }

    pub async fn rebind_char_worldbooks(
        &self,
        character_name: &str,
        primary: Option<String>,
        additional: Vec<String>,
    ) -> Result<TavernCharLorebooksDto, ApplicationError> {
        let name = self.resolve_trusted_character_stem(character_name).await?;
        let _guard = self
            .host_scope_coordinator
            .lock_scope(&character_scope_lock_key(&name))
            .await;
        let raw_card = self
            .character_repository
            .read_character_card_json(&name)
            .await?;
        let mut doc = JsonDocument::parse(raw_card.as_bytes()).map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to parse character card `{name}`: {err}"
            ))
        })?;
        let normalized_primary = primary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let normalized_additional: Vec<String> = additional
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let ext = doc.object_entry(&["data", "extensions"]).map_err(|err| {
            ApplicationError::InternalError(format!(
                "Invalid character extensions object on `{name}`: {err}"
            ))
        })?;
        ext.set(
            "world",
            &Value::String(normalized_primary.clone().unwrap_or_default()),
        );
        ext.set(
            "extra_books",
            &Value::Array(
                normalized_additional
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        self.character_repository
            .write_character_card_json(&name, &doc.to_string(), None, None)
            .await?;
        Ok(TavernCharLorebooksDto {
            primary: normalized_primary,
            additional: normalized_additional,
        })
    }

    pub async fn get_chat_worldbook_name(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<Option<String>, ApplicationError> {
        let (header, _messages) = self.load_raw_chat_records(ctx).await?;
        Ok(header
            .as_ref()
            .and_then(|h| h.pointer("/chat_metadata/world_info"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned))
    }

    pub async fn rebind_chat_worldbook(
        &self,
        ctx: &TavernChatContextDto,
        worldbook_name: Option<String>,
    ) -> Result<TavernChatWorldbookRebindResultDto, ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let chat_key = self.resolve_authoritative_chat_key(ctx).await?;
        let _guard = self
            .host_scope_coordinator
            .lock_scope(&chat_scope_lock_key(&chat_key))
            .await;
        let (header, _messages) = self.load_raw_chat_records(ctx).await?;
        let normalized = worldbook_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let mut meta = header
            .as_ref()
            .and_then(|h| h.get("chat_metadata"))
            .filter(|m| m.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let Some(obj) = meta.as_object_mut() {
            match &normalized {
                Some(name) => {
                    obj.insert("world_info".to_string(), Value::String(name.clone()));
                }
                None => {
                    obj.remove("world_info");
                }
            }
        }
        // Update ONLY chat metadata via `ChatCommitOperation::Metadata` (never clobbering messages!).
        let chat_revision = self.commit_chat_metadata_only(&chat_ref, &meta).await?;
        Ok(TavernChatWorldbookRebindResultDto {
            name: normalized,
            chat_revision: Some(chat_revision),
        })
    }

    pub async fn get_or_create_chat_worldbook(
        &self,
        ctx: &TavernChatContextDto,
        preferred_name: Option<String>,
    ) -> Result<TavernChatWorldbookEnsureResultDto, ApplicationError> {
        let ensure_book_create_only = |book_name: String| async move {
            match self
                .world_info_engine
                .replace_book_entries(&book_name, Vec::new(), WorldBookReplaceMode::CreateOnly)
                .await
            {
                Ok(_) | Err(ApplicationError::Conflict(_)) => Ok(()),
                Err(err) => Err(err),
            }
        };
        if let Some(existing) = self.get_chat_worldbook_name(ctx).await? {
            ensure_book_create_only(existing.clone()).await?;
            return Ok(TavernChatWorldbookEnsureResultDto {
                name: existing,
                chat_revision: None,
            });
        }
        let target_name = preferred_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                let stem = ctx
                    .stable_chat_id
                    .as_deref()
                    .or(ctx.character_id.as_deref())
                    .or(ctx.character_name.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("chat");
                format!("chat-{stem}")
            });
        // Atomic `CreateOnly` creation prevents concurrent empty overwrite (P1-R3-12).
        ensure_book_create_only(target_name.clone()).await?;
        let rebound = self
            .rebind_chat_worldbook(ctx, Some(target_name.clone()))
            .await?;
        Ok(TavernChatWorldbookEnsureResultDto {
            name: target_name,
            chat_revision: rebound.chat_revision,
        })
    }

    pub async fn create_worldbook(
        &self,
        book: &str,
        entries: Vec<TavernLorebookEntryInputDto>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let name = book.trim();
        if name.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Worldbook name must not be empty".to_string(),
            ));
        }
        let _guard = self.lock_target(&format!("worldbook:{name}")).await;
        let built = build_validated_replacement_entries(name, entries)?;
        // Atomic `CreateOnly` check + insert inside one SQLite write transaction (P1-R2-04).
        self.world_info_engine
            .replace_book_entries(name, built, WorldBookReplaceMode::CreateOnly)
            .await
    }

    pub async fn create_or_replace_worldbook(
        &self,
        book: &str,
        entries: Vec<TavernLorebookEntryInputDto>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let name = book.trim();
        if name.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Worldbook name must not be empty".to_string(),
            ));
        }
        let _guard = self.lock_target(&format!("worldbook:{name}")).await;
        let built = build_validated_replacement_entries(name, entries)?;
        self.world_info_engine
            .replace_book_entries(name, built, WorldBookReplaceMode::Upsert)
            .await
    }

    pub async fn delete_worldbook(&self, book: &str) -> Result<bool, ApplicationError> {
        let name = book.trim();
        if name.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Worldbook name must not be empty".to_string(),
            ));
        }
        let _guard = self.lock_target(&format!("worldbook:{name}")).await;
        if self
            .world_info_repository
            .get_world_book_meta(name)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        self.world_info_repository.delete_world_info(name).await?;
        Ok(true)
    }

    pub async fn replace_worldbook(
        &self,
        book: &str,
        entries: Vec<TavernLorebookEntryInputDto>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let name = book.trim();
        if name.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Worldbook name must not be empty".to_string(),
            ));
        }
        let _guard = self.lock_target(&format!("worldbook:{name}")).await;
        let built = build_validated_replacement_entries(name, entries)?;
        self.world_info_engine
            .replace_book_entries(name, built, WorldBookReplaceMode::ReplaceOnly)
            .await
    }
}

fn build_validated_replacement_entries(
    book: &str,
    entries: Vec<TavernLorebookEntryInputDto>,
) -> Result<Vec<WorldEntry>, ApplicationError> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut used_uids = HashSet::with_capacity(entries.len());
    let mut next_uid = 0i64;
    let mut built = Vec::with_capacity(entries.len());
    for input in entries {
        let uid = match input.uid {
            Some(candidate) if candidate < 0 => {
                return Err(ApplicationError::ValidationError(format!(
                    "Worldbook `{book}` entry uid must be non-negative, got {candidate}"
                )));
            }
            Some(candidate) => {
                if !used_uids.insert(candidate) {
                    return Err(ApplicationError::ValidationError(format!(
                        "Duplicate worldbook entry uid {candidate} in `{book}`"
                    )));
                }
                next_uid = next_uid.max(candidate + 1);
                candidate
            }
            None => {
                while used_uids.contains(&next_uid) {
                    next_uid += 1;
                }
                let assigned = next_uid;
                used_uids.insert(assigned);
                next_uid += 1;
                assigned
            }
        };
        let mut entry = WorldEntry::new_default(book, uid, now_ms);
        input.apply_to(&mut entry);
        entry.book_name = book.to_string();
        entry.uid = uid;
        if entry.entry_key.trim().is_empty() {
            entry.entry_key = uid.to_string();
        }
        entry.updated_at_ms = now_ms;
        built.push(entry);
    }
    Ok(built)
}
