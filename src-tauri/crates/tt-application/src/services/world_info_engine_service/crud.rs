use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use crate::errors::ApplicationError;
use crate::services::embedding_service::EmbeddingSourceContext;
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::{WorldBookMeta, WorldEntry, WorldEntryL1Source};
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingModel, VectorMetadata, VectorRecord,
};
use tt_ports::repositories::world_info_repository::{RawWorldEntryInput, WorldBookReplaceMode};

use super::WorldInfoEngineService;
use super::helpers::{entry_embedding_text, entry_vector_hash, vector_collection_id};

impl WorldInfoEngineService {
    // =========================================================================
    // Single-entry CRUD & incremental index maintenance
    // =========================================================================

    pub async fn list_books(&self) -> Result<Vec<WorldBookMeta>, ApplicationError> {
        Ok(self.world_info_repository.list_world_books_meta().await?)
    }

    pub async fn get_book_meta(
        &self,
        book_name: &str,
    ) -> Result<Option<WorldBookMeta>, ApplicationError> {
        Ok(self
            .world_info_repository
            .get_world_book_meta(book_name)
            .await?)
    }

    pub async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, ApplicationError> {
        Ok(self.world_info_repository.list_entries(book_name).await?)
    }

    pub async fn get_entry(
        &self,
        book_name: &str,
        uid: i64,
    ) -> Result<Option<WorldEntry>, ApplicationError> {
        Ok(self.world_info_repository.get_entry(book_name, uid).await?)
    }

    pub async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, ApplicationError> {
        self.upsert_entry_with_revision(book_name, entry, None)
            .await
            .map(|(saved, _)| saved)
    }

    pub async fn upsert_entry_with_revision(
        &self,
        book_name: &str,
        entry: WorldEntry,
        expected_revision: Option<i64>,
    ) -> Result<(WorldEntry, i64), ApplicationError> {
        Ok(self
            .world_info_repository
            .upsert_entry_with_revision(book_name, entry, expected_revision)
            .await?)
    }

    pub async fn upsert_entries_batch(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        self.upsert_entries_batch_with_revision(book_name, entries, None)
            .await
            .map(|(saved, _)| saved)
    }

    pub async fn upsert_entries_batch_with_revision(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        expected_revision: Option<i64>,
    ) -> Result<(Vec<WorldEntry>, i64), ApplicationError> {
        Ok(self
            .world_info_repository
            .upsert_entries_batch_with_revision(book_name, entries, expected_revision)
            .await?)
    }

    pub async fn upsert_raw_entries_with_revision(
        &self,
        book_name: &str,
        entries: Vec<RawWorldEntryInput>,
        original_data_entries: Option<BTreeMap<String, Value>>,
        expected_revision: Option<i64>,
    ) -> Result<(Vec<WorldEntry>, i64), ApplicationError> {
        Ok(self
            .world_info_repository
            .upsert_raw_entries_with_revision(
                book_name,
                entries,
                original_data_entries,
                expected_revision,
            )
            .await?)
    }

    pub async fn replace_book_entries(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        mode: WorldBookReplaceMode,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        Ok(self
            .world_info_repository
            .replace_book_entries(book_name, entries, mode)
            .await?)
    }

    pub async fn delete_entries(
        &self,
        book_name: &str,
        uids: &[i64],
    ) -> Result<usize, ApplicationError> {
        self.delete_entries_with_revision(book_name, uids, None)
            .await
            .map(|(deleted, _)| deleted)
    }

    pub async fn delete_entries_with_revision(
        &self,
        book_name: &str,
        uids: &[i64],
        expected_revision: Option<i64>,
    ) -> Result<(usize, i64), ApplicationError> {
        self.delete_entries_with_options(book_name, uids, expected_revision, false)
            .await
    }

    pub async fn delete_entries_with_options(
        &self,
        book_name: &str,
        uids: &[i64],
        expected_revision: Option<i64>,
        sync_original_data: bool,
    ) -> Result<(usize, i64), ApplicationError> {
        Ok(self
            .world_info_repository
            .delete_entries_with_options(book_name, uids, expected_revision, sync_original_data)
            .await?)
    }

    /// Updates an entry's L1 summary card explicitly (manual user edit or explicit LLM polish).
    pub async fn update_entry_l1(
        &self,
        book_name: &str,
        uid: i64,
        l1_card: String,
        source: WorldEntryL1Source,
    ) -> Result<WorldEntry, ApplicationError> {
        let entry = self
            .world_info_repository
            .get_entry(book_name, uid)
            .await?
            .ok_or_else(|| {
                ApplicationError::NotFound(format!("World entry {book_name}#{uid} not found"))
            })?;
        let (final_card, final_source) = if entry.is_short() {
            // Short entry invariant: <= 250 tokens always stays equal to L2 content.
            (entry.content.clone(), WorldEntryL1Source::Auto)
        } else {
            (l1_card, source)
        };
        Ok(self
            .world_info_repository
            .update_entry_l1(
                book_name,
                uid,
                final_card,
                final_source,
                entry.content_sha256,
            )
            .await?)
    }

    pub async fn export_world_info_png(
        &self,
        name: &str,
        base_png: Option<&[u8]>,
    ) -> Result<Vec<u8>, ApplicationError> {
        Ok(self
            .world_info_repository
            .export_world_info_png(name, base_png)
            .await?)
    }

    /// Incrementally synchronizes `worldinfo-v1.redb` vectors for `book_name` keyed by
    /// `(uid, content_sha256)`. Only embeds entries missing or changed since last sync.
    pub async fn sync_book_vectors(
        &self,
        book_name: &str,
        model: LocalEmbeddingModel,
    ) -> Result<usize, ApplicationError> {
        let entries = self.world_info_repository.list_entries(book_name).await?;
        let ctx = EmbeddingSourceContext::local_default(model);
        let scope = ctx.scope(&vector_collection_id(book_name));
        let any_existing_hashes: HashSet<i64> = self
            .vector_repository
            .list_hashes(&scope)
            .await?
            .into_iter()
            .collect();

        let mut desired_entries: Vec<(i64, &WorldEntry)> = Vec::new();
        let mut desired_hashes = HashSet::<i64>::new();
        for entry in &entries {
            if entry.disabled || entry.content.trim().is_empty() {
                continue;
            }
            let h = entry_vector_hash(entry.uid, &entry.content_sha256);
            if desired_hashes.insert(h) {
                desired_entries.push((h, entry));
            }
        }

        let stale: Vec<i64> = any_existing_hashes
            .iter()
            .copied()
            .filter(|h| !desired_hashes.contains(h))
            .collect();
        if !stale.is_empty() {
            self.vector_repository.delete_hashes(&scope, &stale).await?;
        }

        if desired_entries.is_empty() {
            return Ok(0);
        }

        // Determine active embedding dimension when prior vectors exist so a dimension switch
        // under the same `VectorScope` rebuilds the new dimension partition instead of being
        // shadowed by stale-dimension hashes (`P2-03`).
        let mut precomputed_first: Option<(i64, Vec<f32>)> = None;
        let existing_dim_hashes: HashSet<i64> = if any_existing_hashes.is_empty() {
            HashSet::new()
        } else {
            let (first_hash, first_entry) = desired_entries[0];
            let mut probe = self
                .embedding_service
                .embed_local(model, vec![entry_embedding_text(first_entry)], false)
                .await?;
            let Some(first_vec) = probe.pop() else {
                return Err(ApplicationError::InternalError(format!(
                    "WorldInfo vector embedding returned empty batch for book `{book_name}`"
                )));
            };
            let active_dim = first_vec.len();
            precomputed_first = Some((first_hash, first_vec));
            self.vector_repository
                .list_hashes_for_dimension(&scope, active_dim)
                .await?
                .into_iter()
                .collect()
        };

        let mut records = Vec::<VectorRecord>::new();
        let mut to_embed = Vec::<(i64, &WorldEntry)>::new();
        for (hash, entry) in desired_entries {
            if existing_dim_hashes.contains(&hash) {
                continue;
            }
            if let Some((pre_hash, pre_vec)) = precomputed_first.take() {
                if pre_hash == hash {
                    records.push(VectorRecord {
                        metadata: VectorMetadata {
                            hash,
                            text: entry.entry_key.clone(),
                            index: entry.uid,
                        },
                        embedding: pre_vec,
                    });
                    continue;
                }
                precomputed_first = Some((pre_hash, pre_vec));
            }
            to_embed.push((hash, entry));
        }

        if !to_embed.is_empty() {
            let texts: Vec<String> = to_embed
                .iter()
                .map(|(_, entry)| entry_embedding_text(entry))
                .collect();
            let vectors = self
                .embedding_service
                .embed_local(model, texts, false)
                .await?;
            for ((hash, entry), embedding) in to_embed.into_iter().zip(vectors) {
                records.push(VectorRecord {
                    metadata: VectorMetadata {
                        hash,
                        text: entry.entry_key.clone(),
                        index: entry.uid,
                    },
                    embedding,
                });
            }
        }

        if records.is_empty() {
            return Ok(0);
        }
        let upserted = records.len();
        self.vector_repository.upsert(&scope, records).await?;
        Ok(upserted)
    }

    pub(super) async fn query_vector_books(
        &self,
        books: &[String],
        local_model: LocalEmbeddingModel,
        query_text: &str,
        top_k: usize,
        min_score: f32,
        diagnostics: &mut Vec<String>,
    ) -> Result<Vec<(String, i64, f32)>, ApplicationError> {
        let ctx = EmbeddingSourceContext::local_default(local_model);
        let mut indexed_books = Vec::new();
        let mut unindexed_books = Vec::new();
        for book in books {
            let collection = vector_collection_id(book);
            let scope = ctx.scope(&collection);
            match self.vector_repository.list_hashes(&scope).await {
                Ok(hashes) if !hashes.is_empty() => {
                    indexed_books.push((book.clone(), collection, scope));
                }
                Ok(_) | Err(DomainError::NotFound(_)) => {
                    unindexed_books.push(book.clone());
                }
                Err(err) => {
                    return Err(ApplicationError::InternalError(format!(
                        "WorldInfo vector index hash lookup failed for book `{book}` (collection `{collection}`): {err}"
                    )));
                }
            }
        }
        if indexed_books.is_empty() {
            diagnostics.push(format!(
                "vector: skipped (no indexed vectors in vectors-v2.redb/worldinfo for books [{}])",
                unindexed_books.join(", ")
            ));
            return Ok(Vec::new());
        }
        if !unindexed_books.is_empty() {
            diagnostics.push(format!(
                "vector: unindexed books [{}] skipped in vectors-v2.redb/worldinfo",
                unindexed_books.join(", ")
            ));
        }

        let mut vecs = self
            .embedding_service
            .embed_local(local_model, vec![query_text.to_owned()], true)
            .await
            .map_err(|err| {
                ApplicationError::InternalError(format!(
                    "WorldInfo vector embedding failed for books {:?}: {err}",
                    books
                ))
            })?;
        let Some(query_vec) = vecs.pop() else {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo vector embedding returned empty batch for books {:?}",
                books
            )));
        };

        let mut all_matches = Vec::<(String, i64, f32)>::new();
        for (book, collection, scope) in indexed_books {
            let found = match self
                .vector_repository
                .query(&scope, query_vec.clone(), top_k)
                .await
            {
                Ok(matches) => matches,
                Err(DomainError::NotFound(_)) => {
                    diagnostics.push(format!(
                        "vector: collection `{collection}` for book `{book}` not found during query"
                    ));
                    continue;
                }
                Err(err) => {
                    return Err(ApplicationError::InternalError(format!(
                        "WorldInfo vector query failed for book `{book}` (collection `{collection}`): {err}"
                    )));
                }
            };
            for m in found {
                if m.score >= min_score {
                    all_matches.push((book.clone(), m.metadata.index, m.score));
                }
            }
        }
        all_matches.sort_by(|a, b| b.2.total_cmp(&a.2));
        Ok(all_matches)
    }
}
