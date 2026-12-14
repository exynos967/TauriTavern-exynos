use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::fs;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tt_domain::errors::DomainError;

use crate::chat_directory_identity::{self, SharedChatAliasStore};
use crate::file_system::scan_parallelism;

use super::super::FileChatRepository;
use super::index::ChatStatsCacheEntry;
use super::projection;
use super::{ChatFileDescriptor, FileSignature, SummaryCache, directory_date};

fn scan_jsonl_signatures_blocking(
    dir: &Path,
) -> Result<Vec<(PathBuf, FileSignature)>, DomainError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to read chat directory {:?}: {error}",
                dir
            )));
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!("Failed to read chat directory entry: {error}"))
        })?;
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext == "jsonl") {
            continue;
        }
        if path.file_name().and_then(|value| value.to_str()).is_none() {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) if metadata.file_type().is_symlink() => std::fs::metadata(&path),
            other => other,
        };
        let metadata = match metadata {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to read chat metadata {:?}: {error}",
                    path
                )));
            }
        };
        if !metadata.is_file() {
            continue;
        }
        files.push((
            path,
            FileChatRepository::file_signature_from_metadata(&metadata),
        ));
    }

    Ok(files)
}

impl FileChatRepository {
    pub async fn calculate_character_chat_stats(
        &self,
        character_name: &str,
    ) -> Result<(u64, i64), DomainError> {
        let mut results = self
            .calculate_character_chat_stats_batch(vec![character_name.to_string()])
            .await?;
        results
            .pop()
            .ok_or_else(|| {
                DomainError::InternalError(
                    "Character chat stats batch returned no result".to_string(),
                )
            })?
            .1
    }

    pub async fn calculate_character_chat_stats_batch(
        &self,
        character_names: Vec<String>,
    ) -> Result<Vec<(String, Result<(u64, i64), DomainError>)>, DomainError> {
        let mut results = Vec::with_capacity(character_names.len());
        let semaphore = Arc::new(Semaphore::new(scan_parallelism()));
        let mut jobs = JoinSet::new();

        for character_name in character_names {
            let permit = semaphore.clone().acquire_owned().await.map_err(|_| {
                DomainError::InternalError("Character chat stats scanner gate closed".to_string())
            })?;
            let characters_dir = self.characters_dir.clone();
            let chats_dir = self.chats_dir.clone();
            let chat_aliases = self.chat_aliases.clone();
            let summary_cache = self.summary_cache.clone();

            jobs.spawn(async move {
                let _permit = permit;
                let result = Self::calculate_character_chat_stats_from_parts(
                    &characters_dir,
                    &chats_dir,
                    &chat_aliases,
                    &summary_cache,
                    &character_name,
                )
                .await;
                (character_name, result)
            });
        }

        while let Some(joined) = jobs.join_next().await {
            results.push(joined.map_err(|error| {
                DomainError::InternalError(format!("Character chat stats scanner failed: {error}"))
            })?);
        }
        self.flush_summary_index_best_effort().await;
        Ok(results)
    }

    async fn calculate_character_chat_stats_from_parts(
        characters_dir: &Path,
        chats_dir: &Path,
        chat_aliases: &SharedChatAliasStore,
        summary_cache: &Arc<Mutex<SummaryCache>>,
        character_name: &str,
    ) -> Result<(u64, i64), DomainError> {
        let dir_key = chat_directory_identity::resolve_character_chat_dir_key(
            characters_dir,
            chats_dir,
            chat_aliases,
            character_name,
        )
        .await?;
        let chat_dir = chats_dir.join(dir_key);
        let files = tokio::task::spawn_blocking(move || scan_jsonl_signatures_blocking(&chat_dir))
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("Chat stats directory scan failed: {error}"))
            })??;

        if files.is_empty() {
            return Ok((0, 0));
        }

        let mut total_size = 0;
        let mut latest_date = 0;
        let mut misses = Vec::new();

        {
            let mut cache = summary_cache.lock().await;
            cache.ensure_loaded().await;
            for (path, signature) in files {
                if let Some(entry) = cache.get_stats(&path, signature) {
                    total_size += entry.signature.size;
                    latest_date = latest_date.max(entry.date);
                } else {
                    misses.push((path, signature));
                }
            }
        }

        if misses.is_empty() {
            return Ok((total_size, latest_date));
        }

        let mut resolved = Vec::with_capacity(misses.len());
        for (path, signature) in misses {
            let send_date = projection::read_last_raw_date(&path).await?;
            let entry = ChatStatsCacheEntry {
                signature,
                date: directory_date(send_date.as_ref(), signature.modified_millis),
            };
            total_size += entry.signature.size;
            latest_date = latest_date.max(entry.date);
            resolved.push((path, entry));
        }

        let mut cache = summary_cache.lock().await;
        for (path, entry) in resolved {
            cache.set_stats(&path, entry);
        }

        Ok((total_size, latest_date))
    }

    pub(in crate::repositories::file_chat_repository) async fn get_chat_stats_date(
        summary_cache: &Arc<Mutex<SummaryCache>>,
        descriptor: &ChatFileDescriptor,
    ) -> Result<i64, DomainError> {
        Ok(Self::get_chat_stats_entry(summary_cache, descriptor)
            .await?
            .date)
    }

    async fn get_chat_stats_entry(
        summary_cache: &Arc<Mutex<SummaryCache>>,
        descriptor: &ChatFileDescriptor,
    ) -> Result<ChatStatsCacheEntry, DomainError> {
        let metadata = fs::metadata(&descriptor.path).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read chat metadata {:?}: {error}",
                descriptor.path
            ))
        })?;
        let signature = Self::file_signature_from_metadata(&metadata);

        {
            let mut cache = summary_cache.lock().await;
            cache.ensure_loaded().await;
            if let Some(entry) = cache.get_stats(&descriptor.path, signature) {
                return Ok(entry);
            }
        }

        let send_date = projection::read_last_raw_date(&descriptor.path).await?;
        let entry = ChatStatsCacheEntry {
            signature,
            date: directory_date(send_date.as_ref(), signature.modified_millis),
        };

        let mut cache = summary_cache.lock().await;
        cache.set_stats(&descriptor.path, entry.clone());
        Ok(entry)
    }
}
