use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::errors::ApplicationError;
use crate::services::chat_completion_service::ChatCompletionService;
use crate::services::generation_runtime::GenerationRuntime;
use crate::services::world_compiler_service::{
    ChatCompletionCompilerLlmClient, CompileBooksOptions, CompilerLlmRequest, CompilerLlmResponse,
    PlannedWorldContextRequest, WorldCompilerLlmClient, WorldCompilerService,
    sanitize_error_for_log, sanitize_text_for_log,
};
use crate::test_support::TestSecretRepository;
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::observability::{RequestDescriptionDto, RequestTransportDto};
use tt_contracts::world_info::WorldInfoListItem;
use tt_domain::errors::DomainError;
use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::Personas;
use tt_domain::models::secret::SecretKeys;
use tt_domain::models::settings::revision::{SettingsRevisionTransition, UserSettingsRevision};
use tt_domain::models::settings::{ChatBackupSettings, SettingsSnapshot, TauriTavernSettings};
use tt_domain::models::upstream_failure::{UPSTREAM_NETWORK_CONNECT_FAILED, UpstreamFailure};
use tt_domain::models::world_info::compiler::{
    CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple, CompiledUnit,
    CompilerSourceMode, EntryAudience, EntrySemanticRole, UnitKind, WORLD_IR_VERSION,
};
use tt_domain::models::world_info::distill::{estimate_tokens_fast, refresh_entry_derived_fields};
use tt_domain::models::world_info::{WorldBookMeta, WorldBookScope, WorldEntry, WorldEntryL1Source};
use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
use tt_ports::repositories::chat_completion_repository::{
    ChatCompletionApiConfig, ChatCompletionNormalizationReport, ChatCompletionRepository,
    ChatCompletionRepositoryGenerateResponse, ChatCompletionSource, ChatCompletionStreamDelta,
    ChatCompletionWireCodec, ChatCompletionWirePayloadRequest, EncodedWirePayload, GenerationCall,
    WireRequest,
};
use tt_ports::repositories::prompt_cache_repository::{
    PromptCacheKey, PromptCacheRepository, PromptDigestSnapshot,
};
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::settings_repository::{
    PresetsSettingsSnapshot, SettingsAggregateSignature, SettingsCommitResult, SettingsRepository,
    StoredUserSettings,
};
use tt_ports::repositories::world_compiler_repository::{
    BookManifestUpdate, CompiledUnitFtsHit, WorldCompilerRepository,
};
use tt_ports::repositories::world_info_repository::{
    WorldBookReplaceMode, WorldEntryFtsHit, WorldInfoRepository,
};

// ============================================================================
// In-Memory Test Repositories & Mock LLM Clients
// ============================================================================

#[derive(Default)]
struct InMemoryWorldInfoRepo {
    books: Mutex<HashMap<String, (WorldBookMeta, Vec<WorldEntry>)>>,
    get_entry_overrides: Mutex<HashMap<(String, i64), WorldEntry>>,
    get_entry_calls: AtomicUsize,
}

impl InMemoryWorldInfoRepo {
    async fn set_get_entry_override(&self, book_name: &str, uid: i64, entry: WorldEntry) {
        self.get_entry_overrides
            .lock()
            .await
            .insert((book_name.to_string(), uid), entry);
    }

    async fn put_book(&self, book_name: &str, revision: i64, entries: Vec<WorldEntry>) {
        let meta = WorldBookMeta {
            name: book_name.to_string(),
            display_name: book_name.to_string(),
            book_meta_raw: "{}".to_string(),
            entry_key_order: entries.iter().map(|e| e.entry_key.clone()).collect(),
            entry_count: entries.len(),
            constant_tokens: entries
                .iter()
                .filter(|e| e.constant && !e.disabled)
                .map(|e| e.token_count)
                .sum(),
            revision,
            updated_at_ms: 1_700_000_000_000,
        };
        self.books
            .lock()
            .await
            .insert(book_name.to_string(), (meta, entries));
    }
}

#[async_trait]
impl WorldInfoRepository for InMemoryWorldInfoRepo {
    async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
        Ok(None)
    }
    async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
        Ok(())
    }
    async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
        unimplemented!()
    }
    async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
        unimplemented!()
    }
    async fn finish_commit(&self, _: &str, _: u64) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
        self.books.lock().await.remove(name);
        Ok(())
    }
    async fn import_world_info(
        &self,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
        Ok(self.books.lock().await.keys().cloned().collect())
    }
    async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
        Ok(Vec::new())
    }
    async fn get_world_book_meta(&self, name: &str) -> Result<Option<WorldBookMeta>, DomainError> {
        Ok(self.books.lock().await.get(name).map(|(m, _)| m.clone()))
    }
    async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
        Ok(self
            .books
            .lock()
            .await
            .values()
            .map(|(m, _)| m.clone())
            .collect())
    }
    async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
        Ok(self
            .books
            .lock()
            .await
            .get(book_name)
            .map(|(_, e)| e.clone())
            .unwrap_or_default())
    }
    async fn list_entries_for_books(
        &self,
        book_names: &[String],
    ) -> Result<Vec<WorldEntry>, DomainError> {
        let books = self.books.lock().await;
        let mut out = Vec::new();
        for name in book_names {
            if let Some((_, entries)) = books.get(name) {
                out.extend(entries.iter().cloned());
            }
        }
        Ok(out)
    }
    async fn get_entry(
        &self,
        book_name: &str,
        uid: i64,
    ) -> Result<Option<WorldEntry>, DomainError> {
        self.get_entry_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(overridden) = self
            .get_entry_overrides
            .lock()
            .await
            .get(&(book_name.to_string(), uid))
            .cloned()
        {
            return Ok(Some(overridden));
        }
        Ok(self
            .books
            .lock()
            .await
            .get(book_name)
            .and_then(|(_, entries)| entries.iter().find(|e| e.uid == uid).cloned()))
    }
    async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, DomainError> {
        let mut books = self.books.lock().await;
        let entry_ref = books
            .entry(book_name.to_string())
            .or_insert_with(|| {
                (
                    WorldBookMeta {
                        name: book_name.to_string(),
                        display_name: book_name.to_string(),
                        book_meta_raw: "{}".to_string(),
                        entry_key_order: Vec::new(),
                        entry_count: 0,
                        constant_tokens: 0,
                        revision: 1,
                        updated_at_ms: 0,
                    },
                    Vec::new(),
                )
            });
        if let Some(pos) = entry_ref.1.iter().position(|e| e.uid == entry.uid) {
            entry_ref.1[pos] = entry.clone();
        } else {
            entry_ref.1.push(entry.clone());
        }
        entry_ref.0.entry_count = entry_ref.1.len();
        Ok(entry)
    }
    async fn upsert_entries_batch(
        &self,
        _: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        Ok(entries)
    }
    async fn replace_book_entries(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        _: WorldBookReplaceMode,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.put_book(book_name, 1, entries.clone()).await;
        Ok(entries)
    }
    async fn delete_entries(&self, _: &str, _: &[i64]) -> Result<usize, DomainError> {
        Ok(0)
    }
    async fn update_entry_l1(
        &self,
        _: &str,
        _: i64,
        _: String,
        _: WorldEntryL1Source,
        _: String,
    ) -> Result<WorldEntry, DomainError> {
        unimplemented!()
    }
    async fn search_entries_fts(
        &self,
        _: &str,
        _: Option<&[String]>,
        _: bool,
        _: usize,
    ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
        Ok(Vec::new())
    }
    async fn export_world_info_png(
        &self,
        _: &str,
        _: Option<&[u8]>,
    ) -> Result<Vec<u8>, DomainError> {
        unimplemented!()
    }
}

#[derive(Default)]
struct InMemoryWorldCompilerRepo {
    entries: Mutex<HashMap<(String, i64), CompiledEntryRecord>>,
    units: Mutex<HashMap<String, CompiledUnit>>,
    triples: Mutex<Vec<CompiledTriple>>,
    manifests: Mutex<HashMap<String, CompiledBookManifest>>,
    live_book_revisions: Mutex<HashMap<String, Option<i64>>>,
    publish_calls: AtomicUsize,
}

impl InMemoryWorldCompilerRepo {
    async fn set_live_book_revision(&self, book_name: &str, revision: Option<i64>) {
        self.live_book_revisions
            .lock()
            .await
            .insert(book_name.to_string(), revision);
    }

    fn publish_call_count(&self) -> usize {
        self.publish_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl WorldCompilerRepository for InMemoryWorldCompilerRepo {
    async fn list_compiled_entries(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        let entries = self.entries.lock().await;
        Ok(entries
            .values()
            .filter(|rec| allowed.contains(rec.book_name.as_str()))
            .cloned()
            .collect())
    }

    async fn list_compiled_units(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        let units = self.units.lock().await;
        let mut out: Vec<CompiledUnit> = units
            .values()
            .filter(|u| allowed.contains(u.book_name.as_str()))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
        Ok(out)
    }

    async fn get_compiled_unit(&self, unit_id: &str) -> Result<Option<CompiledUnit>, DomainError> {
        Ok(self.units.lock().await.get(unit_id).cloned())
    }

    async fn list_compiled_triples(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        let triples = self.triples.lock().await;
        Ok(triples
            .iter()
            .filter(|t| allowed.contains(t.book_name.as_str()))
            .cloned()
            .collect())
    }

    async fn list_book_manifests(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledBookManifest>, DomainError> {
        let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        let manifests = self.manifests.lock().await;
        Ok(manifests
            .values()
            .filter(|m| allowed.contains(m.book_name.as_str()))
            .cloned()
            .collect())
    }

    async fn upsert_compiled_entry_bundle(
        &self,
        bundle: CompiledEntryBundle,
    ) -> Result<(), DomainError> {
        self.upsert_compiled_book_bundles(vec![bundle], None).await
    }

    async fn upsert_compiled_book_bundles(
        &self,
        bundles: Vec<CompiledEntryBundle>,
        manifest: Option<CompiledBookManifest>,
    ) -> Result<(), DomainError> {
        let mut entries = self.entries.lock().await;
        let mut units = self.units.lock().await;
        let mut triples = self.triples.lock().await;

        for bundle in bundles {
            let book = bundle.entry.book_name.clone();
            let uid = bundle.entry.uid;
            entries.insert((book.clone(), uid), bundle.entry);

            units.retain(|_, u| !(u.book_name == book && u.uid == uid));
            for unit in bundle.units {
                units.insert(unit.unit_id.clone(), unit);
            }

            triples.retain(|t| !(t.book_name == book && t.uid == uid));
            triples.extend(bundle.triples);
        }

        if let Some(m) = manifest {
            self.manifests.lock().await.insert(m.book_name.clone(), m);
        }

        Ok(())
    }

    async fn prune_stale_book_ir(
        &self,
        book_name: &str,
        live_entries: &[(i64, String)],
    ) -> Result<usize, DomainError> {
        let live: HashMap<i64, &str> = live_entries
            .iter()
            .map(|(uid, sha)| (*uid, sha.as_str()))
            .collect();
        let mut entries = self.entries.lock().await;
        let mut units = self.units.lock().await;
        let mut triples = self.triples.lock().await;

        let stale_uids: HashSet<i64> = entries
            .iter()
            .filter_map(|((b, uid), rec)| {
                if b != book_name {
                    return None;
                }
                let keep = live
                    .get(uid)
                    .is_some_and(|sha| *sha == rec.content_sha256.as_str());
                (!keep).then_some(*uid)
            })
            .collect();

        for uid in &stale_uids {
            entries.remove(&(book_name.to_string(), *uid));
        }
        units.retain(|_, u| !(u.book_name == book_name && stale_uids.contains(&u.uid)));
        triples.retain(|t| !(t.book_name == book_name && stale_uids.contains(&t.uid)));
        Ok(stale_uids.len())
    }

    async fn publish_compiled_book_snapshot(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        live_entries: &[(i64, String)],
        bundles: Vec<CompiledEntryBundle>,
        manifest: BookManifestUpdate,
    ) -> Result<usize, DomainError> {
        self.publish_calls.fetch_add(1, Ordering::SeqCst);

        if book_name.trim().is_empty() {
            return Err(DomainError::InvalidData(
                "publish_compiled_book_snapshot book_name must not be empty".to_string(),
            ));
        }

        for bundle in &bundles {
            if bundle.entry.book_name != book_name {
                return Err(DomainError::InvalidData(format!(
                    "CompiledEntryBundle owner (`{}`#{}) does not match target book `{book_name}`",
                    bundle.entry.book_name, bundle.entry.uid
                )));
            }
        }

        if let BookManifestUpdate::Upsert(ref book_manifest) = manifest
            && book_manifest.book_name != book_name
        {
            return Err(DomainError::InvalidData(format!(
                "CompiledBookManifest book_name (`{}`) does not match target book `{book_name}`",
                book_manifest.book_name
            )));
        }

        let tracked_actual_rev = {
            let revisions = self.live_book_revisions.lock().await;
            revisions.get(book_name).copied()
        };
        if let Some(actual_rev) = tracked_actual_rev {
            match (expected_book_revision, actual_rev) {
                (None, None) => {}
                (None, Some(actual)) => {
                    return Err(DomainError::Conflict(format!(
                        "world book '{book_name}' was created concurrently (expected absent, found revision {actual})"
                    )));
                }
                (Some(expected), None) => {
                    return Err(DomainError::Conflict(format!(
                        "world book '{book_name}' was deleted concurrently (expected revision {expected})"
                    )));
                }
                (Some(expected), Some(actual)) if expected != actual => {
                    return Err(DomainError::Conflict(format!(
                        "world book '{book_name}' revision changed ({expected} -> {actual}) before IR publish"
                    )));
                }
                (Some(_), Some(_)) => {}
            }
        }

        let live: HashMap<i64, &str> = live_entries
            .iter()
            .map(|(uid, sha)| (*uid, sha.as_str()))
            .collect();

        let mut entries = self.entries.lock().await;
        let mut units = self.units.lock().await;
        let mut triples = self.triples.lock().await;
        let mut manifests = self.manifests.lock().await;

        let stale_uids: HashSet<i64> = entries
            .iter()
            .filter_map(|((b, uid), rec)| {
                if b != book_name {
                    return None;
                }
                let keep = live
                    .get(uid)
                    .is_some_and(|sha| *sha == rec.content_sha256.as_str());
                (!keep).then_some(*uid)
            })
            .collect();

        for uid in &stale_uids {
            entries.remove(&(book_name.to_string(), *uid));
        }
        units.retain(|_, u| !(u.book_name == book_name && stale_uids.contains(&u.uid)));
        triples.retain(|t| !(t.book_name == book_name && stale_uids.contains(&t.uid)));

        for bundle in bundles {
            let book = bundle.entry.book_name.clone();
            let uid = bundle.entry.uid;
            entries.insert((book.clone(), uid), bundle.entry);

            units.retain(|_, u| !(u.book_name == book && u.uid == uid));
            for unit in bundle.units {
                units.insert(unit.unit_id.clone(), unit);
            }

            triples.retain(|t| !(t.book_name == book && t.uid == uid));
            triples.extend(bundle.triples);
        }

        match manifest {
            BookManifestUpdate::Upsert(m) => {
                manifests.insert(m.book_name.clone(), m);
            }
            BookManifestUpdate::Delete => {
                manifests.remove(book_name);
            }
            BookManifestUpdate::Keep => {
                if tracked_actual_rev == Some(None) || expected_book_revision.is_none() {
                    manifests.remove(book_name);
                }
            }
        }

        Ok(stale_uids.len())
    }

    async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
        self.entries
            .lock()
            .await
            .retain(|(b, _), _| b != book_name);
        self.units
            .lock()
            .await
            .retain(|_, u| u.book_name != book_name);
        self.triples.lock().await.retain(|t| t.book_name != book_name);
        self.manifests.lock().await.remove(book_name);
        Ok(())
    }

    async fn search_units_fts(
        &self,
        query: &str,
        book_names: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
        let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        let mut terms = Vec::<String>::new();
        let mut seen_terms = HashSet::<String>::new();
        for raw in query.split_whitespace() {
            let lower = raw.trim().to_lowercase();
            if lower.chars().count() >= 2 && seen_terms.insert(lower.clone()) {
                terms.push(lower);
            }
        }
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let units = self.units.lock().await;
        let scoped: Vec<(&CompiledUnit, String)> = units
            .values()
            .filter(|unit| allowed.contains(unit.book_name.as_str()))
            .map(|unit| {
                let haystack = format!(
                    "{}\n{}\n{}\n{}",
                    unit.title,
                    unit.compact_text,
                    unit.activation_condition,
                    unit.trigger_intents.join(" ")
                )
                .to_lowercase();
                (unit, haystack)
            })
            .collect();
        if scoped.is_empty() {
            return Ok(Vec::new());
        }

        let total_scoped = scoped.len() as f64;
        let mut idf_scores = HashMap::<usize, f64>::new();
        let mut hit_counts = HashMap::<usize, usize>::new();
        let mut and_set: Option<HashSet<usize>> = None;
        let mut total_active_idf = 0.0_f64;
        let mut active_terms = 0usize;

        for term in &terms {
            let mut matched_indices = Vec::<usize>::new();
            for (idx, (_, haystack)) in scoped.iter().enumerate() {
                if haystack.contains(term.as_str()) {
                    matched_indices.push(idx);
                }
            }
            if matched_indices.is_empty() {
                and_set = Some(HashSet::new());
                continue;
            }

            let df = matched_indices.len() as f64;
            let idf = ((total_scoped + 1.0) / (df + 0.5)).ln().max(0.15);
            total_active_idf += idf;
            active_terms += 1;

            let matched_set: HashSet<usize> = matched_indices.iter().copied().collect();
            match &mut and_set {
                None => and_set = Some(matched_set),
                Some(existing) if existing.is_empty() => {}
                Some(existing) => existing.retain(|idx| matched_set.contains(idx)),
            }

            for idx in matched_indices {
                *idf_scores.entry(idx).or_insert(0.0) += idf;
                *hit_counts.entry(idx).or_insert(0) += 1;
            }
        }

        let candidate_indices: Vec<usize> = match and_set {
            Some(ids) if !ids.is_empty() => ids.into_iter().collect(),
            _ => hit_counts.keys().copied().collect(),
        };
        if candidate_indices.is_empty() {
            return Ok(Vec::new());
        }

        let avg_idf = (total_active_idf / (active_terms.max(1) as f64)).max(f64::MIN_POSITIVE);
        let mut hits: Vec<(f64, usize, CompiledUnitFtsHit)> = candidate_indices
            .into_iter()
            .map(|idx| {
                let raw_score = idf_scores.get(&idx).copied().unwrap_or(0.0);
                let count = hit_counts.get(&idx).copied().unwrap_or(1);
                let rank = ((raw_score / avg_idf) as f32).max(f32::MIN_POSITIVE);
                (
                    raw_score,
                    count,
                    CompiledUnitFtsHit {
                        unit: scoped[idx].0.clone(),
                        rank,
                    },
                )
            })
            .collect();

        hits.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.unit.unit_id.cmp(&b.2.unit.unit_id))
        });
        hits.truncate(limit);
        Ok(hits.into_iter().map(|(_, _, hit)| hit).collect())
    }
}

type MockLlmHandler =
    Box<dyn Fn(CompilerLlmRequest) -> Result<CompilerLlmResponse, ApplicationError> + Send + Sync>;

struct MockCompilerLlm {
    handler: MockLlmHandler,
    calls: AtomicUsize,
}

impl MockCompilerLlm {
    fn new<F>(f: F) -> Self
    where
        F: Fn(CompilerLlmRequest) -> Result<CompilerLlmResponse, ApplicationError>
            + Send
            + Sync
            + 'static,
    {
        Self {
            handler: Box::new(f),
            calls: AtomicUsize::new(0),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl WorldCompilerLlmClient for MockCompilerLlm {
    async fn complete(
        &self,
        req: CompilerLlmRequest,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.handler)(req)
    }
}

fn extract_slate_unit_ids(user_prompt: &str) -> Vec<String> {
    user_prompt
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix('[')?;
            let end = rest.find(']')?;
            Some(rest[..end].to_string())
        })
        .collect()
}

fn make_entry(
    book: &str,
    uid: i64,
    comment: &str,
    keys: &[&str],
    content: &str,
    constant: bool,
) -> WorldEntry {
    let mut entry = WorldEntry::new_default(book, uid, 1_700_000_000_000);
    entry.comment = comment.to_string();
    entry.keys = keys.iter().map(|s| (*s).to_string()).collect();
    entry.content = content.to_string();
    entry.constant = constant;
    refresh_entry_derived_fields(&mut entry, false);
    entry
}

// ============================================================================
// Offline Compiler Tests
// ============================================================================

#[tokio::test]
async fn offline_compiler_caches_by_sha_filters_non_foreground_breaks_sql_and_enriches_preserving_spans() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let long_nian_content = format!(
        "<基础档案>\n{}\n阵营：岁家、炎国\n归属：罗德岛\n</基础档案>\n\n\
         <性格与癖好>\n{}\n</性格与癖好>\n\n\
         <战斗与锻造>\n{}\n</战斗与锻造>",
        "年是炎国岁家十二代理之一，常驻罗德岛，性格豪爽懒散但行事莫测，喜欢到处搜罗稀奇金属与矿石。".repeat(6),
        "她极度热衷于拍怪兽烂片，经常拉着干员客串特效导演；饮食上无辣不欢，最爱超辣牛油火锅。".repeat(6),
        "年精通炎国古法冶金术，战斗时手持沉重的铸造锤与炽热盾牌，可以瞬间重铸合金防线。".repeat(6),
    );
    let nian_entry = make_entry("明日方舟", 1, "年", &["年", "Nian"], &long_nian_content, false);
    assert!(nian_entry.token_count > 220);

    let mvu_entry = make_entry(
        "明日方舟",
        2,
        "01_[mvu_update] 状态同步",
        &[],
        "Update character stats JSON every turn.",
        true,
    );
    let initvar_entry = make_entry(
        "明日方舟",
        3,
        "[initvar] 初始化变量",
        &[],
        "setvar('hp', 100);",
        true,
    );
    let base64_blob_entry = make_entry(
        "明日方舟",
        4,
        "贴图资源包",
        &["贴图"],
        &"A".repeat(2000),
        false,
    );
    let sql_guarded_entry = make_entry(
        "明日方舟",
        5,
        "隐藏支线",
        &["密室"],
        "<if sql=\"SELECT flag FROM quests WHERE id=1\">绝密支线触发内容</if>",
        false,
    );

    wi_repo
        .put_book(
            "明日方舟",
            1,
            vec![
                nian_entry.clone(),
                mvu_entry,
                initvar_entry,
                base64_blob_entry,
                sql_guarded_entry,
            ],
        )
        .await;

    // 1. Local pass compiles all 5 entries, skips non-foreground indexing, circuit-breaks SQL.
    let local_report = service
        .compile_books(&["明日方舟".to_string()], &CompileBooksOptions::default(), None)
        .await
        .expect("local compile succeeds");

    assert_eq!(local_report.books_processed, 1);
    assert_eq!(local_report.entries_filtered_non_foreground, 3); // mvu_update, initvar, base64
    assert_eq!(local_report.entries_compiled_local, 2); // nian + sql_guarded
    assert_eq!(local_report.entries_compiled_llm, 0);
    assert_eq!(local_report.entries_skipped_cached, 0);

    let stored_entries = compiler_repo
        .list_compiled_entries(&["明日方舟".to_string()])
        .await
        .unwrap();
    assert_eq!(stored_entries.len(), 5);
    assert_eq!(
        stored_entries.iter().find(|e| e.uid == 2).unwrap().audience,
        EntryAudience::BackgroundUpdaterOnly
    );
    assert_eq!(
        stored_entries.iter().find(|e| e.uid == 3).unwrap().audience,
        EntryAudience::SystemOnly
    );
    assert_eq!(
        stored_entries.iter().find(|e| e.uid == 4).unwrap().audience,
        EntryAudience::SystemOnly
    );
    assert!(
        stored_entries
            .iter()
            .find(|e| e.uid == 5)
            .unwrap()
            .guarded_external_predicate
            .is_some()
    );

    let local_units = compiler_repo
        .list_compiled_units(&["明日方舟".to_string()])
        .await
        .unwrap();
    assert!(local_units.len() >= 3);
    // Non-foreground and SQL-guarded entries must produce ZERO units.
    assert!(local_units.iter().all(|u| u.uid == 1));
    let original_spans: HashMap<String, (usize, usize)> = local_units
        .iter()
        .map(|u| (u.unit_id.clone(), (u.byte_start, u.byte_end)))
        .collect();

    // 2. Re-running local compile with unchanged SHA skips ALL 5 entries via cache.
    let cached_report = service
        .compile_books(&["明日方舟".to_string()], &CompileBooksOptions::default(), None)
        .await
        .expect("cached compile succeeds");
    assert_eq!(cached_report.entries_skipped_cached, 5);
    assert_eq!(cached_report.entries_compiled_local, 0);

    // 3. Running with use_llm=true upgrades ONLY the long foreground local entry (>220 tok)
    //    and skips cached non-foreground & SQL-guarded entries!
    let mock_llm = MockCompilerLlm::new(|req| {
        let parsed_req: Value = serde_json::from_str(&req.user_prompt).unwrap();
        let input_units = parsed_req["units"].as_array().unwrap();
        let first_id = input_units[0]["unit_id"].as_str().unwrap();
        let second_id = input_units[1]["unit_id"].as_str().unwrap();
        let third_id = input_units[2]["unit_id"].as_str().unwrap();

        let body = json!({
            "core_card": "年（岁家代理、炎国冶金师，常驻罗德岛）：爱拍怪兽烂片、无辣不欢，武器铸造锤。",
            "disambiguation_hints": ["岁家", "炎国", "罗德岛", "冶金师"],
            "units": [
                {
                    "unit_id": first_id,
                    "facet": "core",
                    "domain_slot": "entity:core",
                    "title": "年 · 岁家核心档案",
                    "compact_text": "年是炎国岁家十二代理之一，常驻罗德岛，性格豪爽懒散。",
                    "activation_condition": "提及岁家、炎国代理或年本人身份时启用",
                    "trigger_intents": ["岁家", "炎国代理", "罗德岛冶金师"]
                },
                {
                    "unit_id": second_id,
                    "facet": "personality",
                    "domain_slot": "entity:personality",
                    "title": "年 · 烂片导演与吃辣癖好",
                    "compact_text": "痴迷拍摄低成本怪兽烂片，无辣不欢最爱超辣火锅。",
                    "activation_condition": "角色讨论拍怪兽电影、烂片或极辣火锅时启用",
                    "trigger_intents": ["拍烂片", "拍怪兽烂片", "无辣不欢", "超辣火锅"]
                },
                {
                    "unit_id": third_id,
                    "facet": "abilities",
                    "domain_slot": "entity:abilities",
                    "title": "年 · 铸造锤与古法锻造",
                    "compact_text": "使用重型铸造锤与炽热盾牌，精通古法冶金重铸。",
                    "activation_condition": "涉及铸造锤、锻造冶金或高热金属防线时启用",
                    "trigger_intents": ["铸造锤", "古法锻造", "冶金术"]
                },
                {
                    "unit_id": "hallucinated#999#u00",
                    "facet": "core",
                    "title": "Should Be Ignored",
                    "compact_text": "Never persisted"
                }
            ],
            "triples": [
                { "subject": "年", "predicate": "归属", "object": "岁家", "view_kind": "world", "unit_id": first_id },
                { "subject": "年", "predicate": "喜爱", "object": "拍烂片", "view_kind": "world", "unit_id": second_id },
                { "subject": "年", "predicate": "武器", "object": "铸造锤", "view_kind": "world", "unit_id": third_id }
            ]
        });

        Ok(CompilerLlmResponse {
            text: format!("```json\n{body}\n```"),
            prompt_tokens: 420,
            completion_tokens: 210,
        })
    });

    let llm_report = service
        .compile_books(
            &["明日方舟".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 4,
            },
            Some(&mock_llm),
        )
        .await
        .expect("llm compile succeeds");

    assert_eq!(mock_llm.call_count(), 1);
    assert_eq!(llm_report.entries_compiled_llm, 1);
    assert_eq!(llm_report.entries_skipped_cached, 4);
    assert_eq!(llm_report.llm_prompt_tokens, 420);
    assert_eq!(llm_report.llm_completion_tokens, 210);

    let enriched_units = compiler_repo
        .list_compiled_units(&["明日方舟".to_string()])
        .await
        .unwrap();
    // Hallucinated unit must NOT be inserted; all Rust byte spans must remain identical!
    assert_eq!(enriched_units.len(), original_spans.len());
    for unit in &enriched_units {
        let (orig_start, orig_end) = original_spans[&unit.unit_id];
        assert_eq!(unit.byte_start, orig_start);
        assert_eq!(unit.byte_end, orig_end);
        assert!(
            unit.source_span()
                .extract_slice(&nian_entry.content)
                .is_some(),
            "byte span must stay UTF-8 valid"
        );
    }

    let nian_rec = compiler_repo
        .list_compiled_entries(&["明日方舟".to_string()])
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.uid == 1)
        .unwrap();
    assert_eq!(nian_rec.compiler_mode, CompilerSourceMode::LlmCompiled);
    assert!(nian_rec.core_card.contains("铸造锤"));

    // 4. Deleting entries from the book prunes stale IR cleanly.
    wi_repo
        .put_book("明日方舟", 2, vec![nian_entry.clone()])
        .await;
    let prune_report = service
        .compile_books(&["明日方舟".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(prune_report.entries_skipped_cached, 1);
    assert_eq!(
        compiler_repo
            .list_compiled_entries(&["明日方舟".to_string()])
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn offline_compiler_falls_back_gracefully_on_malformed_llm_json_and_dedups_skills() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let skill_text = "【文风规则】禁止使用陈词滥调和机械排比，叙述必须克制而有电影镜头感，用具体动作与环境反差代替直白心理独白。".repeat(8);
    let skill_a = make_entry("文风包", 10, "反八股文风 A", &["文风"], &skill_text, true);
    let skill_b = make_entry("文风包", 11, "反八股文风 B", &["笔法"], &skill_text, true);
    wi_repo.put_book("文风包", 1, vec![skill_a, skill_b]).await;

    let broken_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: "Sorry, not JSON at all!".to_string(),
            prompt_tokens: 100,
            completion_tokens: 12,
        })
    });

    let report = service
        .compile_books(
            &["文风包".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 2,
            },
            Some(&broken_llm),
        )
        .await
        .expect("fallback must succeed");

    assert_eq!(report.entries_compiled_llm, 0);
    assert_eq!(report.entries_compiled_local, 2);
    assert_eq!(report.diagnostics.len(), 2);

    // Persisted IR must remain lossless per entry (both uid 10 and uid 11 retain units);
    // cross-entry skill deduplication runs dynamically in memory during online planning!
    let units = compiler_repo
        .list_compiled_units(&["文风包".to_string()])
        .await
        .unwrap();
    let first_count = units.iter().filter(|u| u.uid == 10).count();
    let second_count = units.iter().filter(|u| u.uid == 11).count();
    assert!(
        first_count >= 1 && second_count >= 1,
        "persisted IR must keep full units for both entries (no destructive offline dedup): {units:?}"
    );
}

// ============================================================================
// Planner Tests: False-Positive Rejection, Zero-Keyword PPR, Implicit Mechanics,
// Sensory Spam Suppression, and 1-Hop RLM Atomic Verbatim Closure
// ============================================================================

async fn seed_nian_and_mechanics_world(
    wi_repo: &Arc<InMemoryWorldInfoRepo>,
    compiler_repo: &Arc<InMemoryWorldCompilerRepo>,
) {
    let nian_content = "<基础档案>\n年是炎国岁家十二代理之一，常驻罗德岛，性格豪爽懒散。\n阵营：岁家\n归属：罗德岛\n</基础档案>\n\n\
                        <性格与爱好>\n平时热爱拍怪兽烂片，经常拖着干员当演员；饮食上无辣不欢。\n</性格与爱好>\n\n\
                        <武器与技艺>\n战斗时挥舞重型铸造锤，精通炎国古法锻造。\n</武器与技艺>";
    let nian_entry = make_entry("融合世界", 1, "年", &["年", "Nian"], nian_content, false);

    let jiedeng_content = "【借灯渡劫玩法规则】当角色试图突破境界、结丹或引动天劫时，必须先向阴司借三盏续命魂灯：\n\
                           1. 第一盏抵消心魔反噬；\n\
                           2. 第二盏承接九霄天雷；\n\
                           3. 渡劫完成后须在七日内归还灯油，否则触发债主追魂事件。";
    let jiedeng_entry = make_entry(
        "融合世界",
        2,
        "玩法机制：借灯渡劫",
        &["借灯渡劫"],
        jiedeng_content,
        true,
    );

    let mvu_entry = make_entry(
        "融合世界",
        3,
        "[mvu_update] 自动变量更新",
        &[],
        "update variables after turn",
        true,
    );
    let sql_entry = make_entry(
        "融合世界",
        4,
        "SQL守卫条目",
        &["今年", "突破境界"],
        "<if sql=\"SELECT 1\">不应被召回的SQL门控剧情</if>",
        false,
    );

    wi_repo
        .put_book(
            "融合世界",
            1,
            vec![nian_entry.clone(), jiedeng_entry.clone(), mvu_entry, sql_entry],
        )
        .await;

    // Seed clean compiled IR with rich trigger_intents and triples (simulating LLM-compiled IR).
    let core_start = nian_content.find("<基础档案>").unwrap();
    let core_end = nian_content.find("</基础档案>").unwrap() + "</基础档案>".len();
    let pers_start = nian_content.find("<性格与爱好>").unwrap();
    let pers_end = nian_content.find("</性格与爱好>").unwrap() + "</性格与爱好>".len();
    let abil_start = nian_content.find("<武器与技艺>").unwrap();
    let abil_end = nian_content.find("</武器与技艺>").unwrap() + "</武器与技艺>".len();

    let nian_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "融合世界".to_string(),
            uid: 1,
            content_sha256: nian_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "年（岁家代理，炎国冶金师，常驻罗德岛）。".to_string(),
            disambiguation_hints: vec![
                "岁家".to_string(),
                "炎国".to_string(),
                "罗德岛".to_string(),
            ],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "融合世界#1#u00:core".to_string(),
                book_name: "融合世界".to_string(),
                uid: 1,
                content_sha256: nian_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "entity:core".to_string(),
                exclusive_group: String::new(),
                title: "年 · 核心档案".to_string(),
                compact_text: "年是炎国岁家十二代理之一，常驻罗德岛，性格豪爽懒散。".to_string(),
                activation_condition: "角色年出场或提及岁家代理时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["岁家".to_string(), "炎国代理".to_string()],
                byte_start: core_start,
                byte_end: core_end,
                token_count: estimate_tokens_fast(&nian_content[core_start..core_end]),
            },
            CompiledUnit {
                unit_id: "融合世界#1#u01:personality".to_string(),
                book_name: "融合世界".to_string(),
                uid: 1,
                content_sha256: nian_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "personality".to_string(),
                domain_slot: "entity:personality".to_string(),
                exclusive_group: String::new(),
                title: "年 · 性格与怪兽烂片癖好".to_string(),
                compact_text: "热衷拍怪兽烂片、无辣不欢。".to_string(),
                activation_condition: "提及拍烂片、怪兽电影或吃超辣火锅时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec![
                    "拍烂片".to_string(),
                    "拍怪兽烂片".to_string(),
                    "无辣不欢".to_string(),
                ],
                byte_start: pers_start,
                byte_end: pers_end,
                token_count: estimate_tokens_fast(&nian_content[pers_start..pers_end]),
            },
            CompiledUnit {
                unit_id: "融合世界#1#u02:abilities".to_string(),
                book_name: "融合世界".to_string(),
                uid: 1,
                content_sha256: nian_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "abilities".to_string(),
                domain_slot: "entity:abilities".to_string(),
                exclusive_group: String::new(),
                title: "年 · 铸造锤与锻造".to_string(),
                compact_text: "挥舞重型铸造锤，精通炎国古法锻造。".to_string(),
                activation_condition: "提及铸造锤或古法锻造时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["铸造锤".to_string(), "古法锻造".to_string()],
                byte_start: abil_start,
                byte_end: abil_end,
                token_count: estimate_tokens_fast(&nian_content[abil_start..abil_end]),
            },
        ],
        triples: vec![
            CompiledTriple {
                book_name: "融合世界".to_string(),
                uid: 1,
                subject: "年".to_string(),
                predicate: "归属".to_string(),
                object: "岁家".to_string(),
                view_kind: tt_domain::models::world_info::compiler::TripleViewKind::World,
                unit_id: "融合世界#1#u00:core".to_string(),
                weight: 0.95,
            },
            CompiledTriple {
                book_name: "融合世界".to_string(),
                uid: 1,
                subject: "年".to_string(),
                predicate: "喜爱".to_string(),
                object: "拍烂片".to_string(),
                view_kind: tt_domain::models::world_info::compiler::TripleViewKind::World,
                unit_id: "融合世界#1#u01:personality".to_string(),
                weight: 0.9,
            },
            CompiledTriple {
                book_name: "融合世界".to_string(),
                uid: 1,
                subject: "年".to_string(),
                predicate: "武器".to_string(),
                object: "铸造锤".to_string(),
                view_kind: tt_domain::models::world_info::compiler::TripleViewKind::World,
                unit_id: "融合世界#1#u02:abilities".to_string(),
                weight: 0.9,
            },
        ],
    };

    let jiedeng_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "融合世界".to_string(),
            uid: 2,
            content_sha256: jiedeng_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "借灯渡劫：突破境界须借三盏魂灯，七日内还灯油。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "融合世界#2#u00:mechanics".to_string(),
            book_name: "融合世界".to_string(),
            uid: 2,
            content_sha256: jiedeng_entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: "skill:breakthrough_rules".to_string(),
            title: "借灯渡劫玩法规则".to_string(),
            compact_text: "突破境界或引动天劫时必须向阴司借三盏续命魂灯，七日内归还灯油。".to_string(),
            activation_condition: "当角色尝试突破境界、筑基结丹或面对天劫时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec![
                "突破境界".to_string(),
                "渡劫".to_string(),
                "引动天劫".to_string(),
                "结丹".to_string(),
            ],
            byte_start: 0,
            byte_end: jiedeng_content.len(),
            token_count: estimate_tokens_fast(jiedeng_content),
        }],
        triples: Vec::new(),
    };

    let mvu_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "融合世界".to_string(),
            uid: 3,
            content_sha256: "mvu".to_string(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::Executable,
            audience: EntryAudience::BackgroundUpdaterOnly,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: String::new(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: Vec::new(),
        triples: Vec::new(),
    };

    let sql_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "融合世界".to_string(),
            uid: 4,
            content_sha256: "sql".to_string(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::Executable,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: String::new(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: Some("guarded_sql_if_predicate".to_string()),
            compiled_at_ms: 1_700_000_000_000,
        },
        units: Vec::new(),
        triples: Vec::new(),
    };

    compiler_repo
        .upsert_compiled_book_bundles(
            vec![nian_bundle, jiedeng_bundle, mvu_bundle, sql_bundle],
            None,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn planner_rejects_single_char_false_positive_jinnian_vs_nian() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    seed_nian_and_mechanics_world(&wi_repo, &compiler_repo).await;
    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "融合世界".to_string())],
        user_input: "今年冬天天气真冷，你有什么过节安排吗？".to_string(),
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, None)
        .await
        .expect("plan succeeds");

    assert_eq!(result.trace.filtered_background_only_count, 1);
    assert_eq!(result.trace.blocked_guarded_predicates.len(), 1);
    assert!(
        result
            .trace
            .ambiguous_quarantined_refs
            .iter()
            .any(|r| r.contains("key=年")),
        "single-char key `年` must be quarantined: {:?}",
        result.trace.ambiguous_quarantined_refs
    );
    assert!(
        !result.trace.rejected_false_positives.is_empty(),
        "false-positive single-char match must be explicitly rejected"
    );
    assert!(
        !result.brief.text.contains("岁家") && !result.brief.text.contains("铸造锤"),
        "character 年 must NOT leak into brief for everyday `今年`: {}",
        result.brief.text
    );
}

#[tokio::test]
async fn planner_recalls_zero_keyword_metaphors_via_intent_and_ppr() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    seed_nian_and_mechanics_world(&wi_repo, &compiler_repo).await;
    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Note: literal character name `年` and `Nian` NEVER appear in user_input!
    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "融合世界".to_string())],
        user_input: "听说有人整天拉着干员拍烂片，还扛着一把重型铸造锤？".to_string(),
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, None)
        .await
        .expect("plan succeeds");

    assert!(
        result
            .brief
            .included_unit_ids
            .contains(&"融合世界#1#u01:personality".to_string()),
        "metaphor `拍烂片` must recall personality unit: {:?}",
        result.brief.included_unit_ids
    );
    assert!(
        result
            .brief
            .included_unit_ids
            .contains(&"融合世界#1#u02:abilities".to_string()),
        "metaphor `铸造锤` must recall abilities unit: {:?}",
        result.brief.included_unit_ids
    );
    assert!(
        result
            .trace
            .ppr_promoted_units
            .contains(&"融合世界#1#u00:core".to_string()),
        "PPR must promote `u00:core` across the entity graph without literal keyword: {:?}",
        result.trace.ppr_promoted_units
    );
    assert!(
        result.brief.text.contains("岁家"),
        "PPR-promoted core card must appear in <scene_brief>: {}",
        result.brief.text
    );
}

#[tokio::test]
async fn planner_activates_implicit_novel_gameplay_mechanics_without_naming_rule() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    seed_nian_and_mechanics_world(&wi_repo, &compiler_repo).await;
    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // User NEVER says `借灯渡劫`, only expresses the implicit action `突破境界`.
    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "融合世界".to_string())],
        user_input: "我盘膝静坐运转灵力，打算就在今晚尝试突破境界。".to_string(),
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, None)
        .await
        .expect("plan succeeds");

    assert!(
        result
            .brief
            .included_unit_ids
            .contains(&"融合世界#2#u00:mechanics".to_string()),
        "implicit gameplay mechanics `借灯渡劫` must activate: {:?}",
        result.brief.included_unit_ids
    );
    assert!(result.brief.text.contains("<scene_craft_and_rules>"));
    assert!(result.brief.text.contains("三盏续命魂灯"));
}

#[tokio::test]
async fn planner_suppresses_parallel_sensory_spam_and_enforces_exclusive_group_limit() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let sensory_specs = [
        (
            1,
            "五感描写引擎：足部微距触觉",
            &["鞋子", "袜子", "冷雨"][..],
            "【五感描写引擎·足部触觉】围绕赤足、足尖、脚踝线条与温热木地板的接触压力展开细腻特写与呼吸节拍。",
        ),
        (
            2,
            "五感描写引擎：丝袜光影质感",
            &["鞋子", "袜子", "脱下"][..],
            "【五感描写引擎·丝袜光影】放大尼龙丝袜在暖黄灯影下的织纹反光、褶皱延展与慢镜头滑动轨迹。",
        ),
        (
            3,
            "五感描写引擎：嗅觉温度氛围",
            &["鞋子", "冷雨", "窗外"][..],
            "【五感描写引擎·嗅觉温度】渲染雨后湿润空气、淡淡体温散发与贴近颈侧时的细微热气流动。",
        ),
        (
            4,
            "五感描写引擎：声响与脚步回音",
            &["鞋子", "下雨", "烛台"][..],
            "【五感描写引擎·听觉回音】捕捉赤足踏过地板的轻响、衣料摩挲声与压低嗓音时的轻微喘息。",
        ),
        (
            5,
            "五感描写引擎：微距视线聚焦",
            &["鞋子", "袜子", "烛台"][..],
            "【五感描写引擎·视觉特写】通过极近景镜头缓慢扫过眉眼涟漪、唇角微颤与指尖停顿的微表情。",
        ),
    ];
    let entries: Vec<WorldEntry> = sensory_specs
        .into_iter()
        .map(|(uid, comment, keys, content)| {
            make_entry("感官杂烩", uid, comment, keys, content, false)
        })
        .collect();
    wi_repo.put_book("感官杂烩", 1, entries).await;
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo);

    // Zero-config on-demand local compilation + ordinary errand mentioning `鞋子` & `冷雨`.
    let ordinary_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "感官杂烩".to_string())],
        user_input: "窗外下着冷雨，我穿好鞋子脱下围巾出门去街口买两斤苹果。".to_string(),
        ..Default::default()
    };
    let ordinary = service
        .plan_world_context(&ordinary_req, None)
        .await
        .expect("ordinary plan succeeds");

    assert!(
        ordinary.trace.candidate_unit_count == 2,
        "sensory_craft candidates must be capped at 2 in Candidate Slate, got {}",
        ordinary.trace.candidate_unit_count
    );
    assert!(
        ordinary.brief.included_unit_ids.is_empty(),
        "sensory spam must be suppressed to 0 in ordinary scenes: {:?}",
        ordinary.brief.included_unit_ids
    );
    assert!(!ordinary.trace.rejected_false_positives.is_empty());

    // Even if an LLM reconstructor mistakenly tries to select 2 competing sensory skills from
    // DIFFERENT books sharing default `skill:sensory_craft`, Rust hard-enforces book-level
    // exclusivity (strictly AT MOST 1 winning sensory engine book)!
    let competing_entry = make_entry(
        "竞品感官引擎",
        1,
        "五感描写引擎：竞品慢镜头特写",
        &["赤足", "丝袜", "足尖"],
        "【竞品五感描写引擎】放大赤足足尖微距触碰、丝袜光影细节与慢镜头呼吸节奏。",
        false,
    );
    wi_repo
        .put_book("竞品感官引擎", 1, vec![competing_entry])
        .await;

    let greedy_llm = MockCompilerLlm::new(|req| {
        let slate_ids = extract_slate_unit_ids(&req.user_prompt);
        let book_a_id = slate_ids
            .iter()
            .find(|id| id.starts_with("感官杂烩#"))
            .cloned()
            .expect("slate should include a sensory candidate from 感官杂烩");
        let book_b_id = slate_ids
            .iter()
            .find(|id| id.starts_with("竞品感官引擎#"))
            .cloned()
            .expect("slate should include a competing sensory candidate from 竞品感官引擎");
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [book_a_id, book_b_id],
                "rejected_false_positives": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 45,
        })
    });

    let sensual_req = PlannedWorldContextRequest {
        scoped_books: vec![
            (WorldBookScope::Global, "感官杂烩".to_string()),
            (WorldBookScope::Global, "竞品感官引擎".to_string()),
        ],
        user_input: "她赤足踏在木地板上，镜头慢镜头特写丝袜与足尖微距触碰。".to_string(),
        use_llm_reconstructor: true,
        ..Default::default()
    };
    let sensual = service
        .plan_world_context(&sensual_req, Some(&greedy_llm))
        .await
        .expect("llm plan succeeds");
    assert_eq!(
        sensual.brief.included_unit_ids.len(),
        1,
        "exclusive_group must strictly cap competing sensory books to 1: {:?}",
        sensual.brief.included_unit_ids
    );
    assert!(
        sensual
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("exclusive_group_enforced")),
        "dropping competing sensory entry must be logged: {:?}",
        sensual.trace.diagnostics
    );
}

#[tokio::test]
async fn planner_executes_one_hop_rlm_atomic_closure_for_exact_verbatim_spans() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let outfit_padding = "礼服以深海蓝丝绒剪裁而成，肩部缀有流苏银链，腰身收束得利落而挺拔，袖口带有多层蕾丝与星象暗纹，在灯光下会泛起微弱的冷色光泽。".repeat(5);
    let hidden_detail = "裙摆最内侧暗袋旁用银丝绣着精确编号「AZ-0419-STARLIGHT」与铭文「星辉永不坠落」。";
    let huge_entry_content = format!(
        "<基础档案>\n{}\n</基础档案>\n\n<礼服与配饰>\n{}\n{}\n</礼服与配饰>\n\n<战斗装备>\n{}\n</战斗装备>",
        "圣路易斯是白鹰轻巡洋舰，性格优雅从容，习惯在港区晚宴中负责礼宾接待。".repeat(10),
        outfit_padding,
        hidden_detail,
        "配备三联装152毫米主炮与防空副炮阵列，擅长中近距离火力压制与护航支援。".repeat(10),
    );

    let entry = make_entry(
        "碧蓝航线",
        7,
        "圣路易斯",
        &["圣路易斯"],
        &huge_entry_content,
        false,
    );
    wi_repo.put_book("碧蓝航线", 1, vec![entry]).await;

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
    service
        .compile_books(&["碧蓝航线".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();

    // Verify `hidden_detail` lives inside `outfit_unit`'s raw UTF-8 span yet was truncated out of `compact_text`!
    let units = compiler_repo
        .list_compiled_units(&["碧蓝航线".to_string()])
        .await
        .unwrap();
    let outfit_unit = units
        .iter()
        .find(|u| {
            u.facet == "outfit"
                && u.source_span()
                    .extract_slice(&huge_entry_content)
                    .is_some_and(|s| s.contains("AZ-0419-STARLIGHT"))
        })
        .expect("outfit facet containing hidden detail extracted");
    assert!(
        !outfit_unit.compact_text.contains("AZ-0419-STARLIGHT"),
        "fixture must test compression gap where compact_text omits tail detail"
    );

    // 1. Deterministic safety net triggers 1-hop verbatim fetch on concrete detail question.
    let detail_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, "碧蓝航线".to_string())],
        user_input: "圣路易斯那件晚礼服裙摆内侧绣着的编号和铭文分别是什么？".to_string(),
        token_budget: 2200,
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };
    let local_res = service
        .plan_world_context(&detail_req, None)
        .await
        .expect("detail plan succeeds");

    assert!(
        local_res
            .trace
            .verbatim_spans_fetched
            .contains(&outfit_unit.unit_id),
        "deterministic safety net must fetch outfit verbatim span: {:?}",
        local_res.trace.verbatim_spans_fetched
    );
    assert!(
        local_res.brief.text.contains("AZ-0419-STARLIGHT")
            && local_res.brief.text.contains("星辉永不坠落"),
        "verbatim slice must inject exact hidden inscription into <scene_brief>: {}",
        local_res.brief.text
    );
    assert!(
        wi_repo.get_entry_calls.load(Ordering::SeqCst) >= 1,
        "1-hop atomic closure must read raw entry from WorldInfoRepository"
    );

    // 2. LLM Reconstructor explicitly listing `need_verbatim_spans` also fetches exact span
    //    and skips unrelated 10x combat section.
    let outfit_uid = outfit_unit.unit_id.clone();
    let rlm_llm = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [outfit_uid],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [outfit_uid],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 310,
            completion_tokens: 72,
        })
    });

    let llm_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                use_llm_reconstructor: true,
                ..detail_req.clone()
            },
            Some(&rlm_llm),
        )
        .await
        .expect("llm rlm plan succeeds");

    assert_eq!(llm_res.trace.reconstructor_prompt_tokens, 310);
    assert_eq!(llm_res.trace.reconstructor_completion_tokens, 72);
    assert_eq!(llm_res.trace.verbatim_spans_fetched, vec![outfit_unit.unit_id.clone()]);
    assert!(llm_res.brief.text.contains("AZ-0419-STARLIGHT"));
    assert!(
        !llm_res.brief.text.contains("三联装152毫米主炮"),
        "unrelated huge combat section must NOT be dumped when only outfit span was requested"
    );

    // 3. Even if the LLM omits `need_verbatim_spans` while selecting the compressed outfit unit,
    //    the deterministic safety net still fetches ONLY the selected compressed unit!
    let outfit_uid_2 = outfit_unit.unit_id.clone();
    let forgetful_llm = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_characters": [outfit_uid_2],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 200,
            completion_tokens: 30,
        })
    });
    let rescued_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                use_llm_reconstructor: true,
                ..detail_req
            },
            Some(&forgetful_llm),
        )
        .await
        .expect("rescued plan succeeds");
    assert_eq!(
        rescued_res.trace.verbatim_spans_fetched,
        vec![outfit_unit.unit_id.clone()]
    );
    assert!(rescued_res.brief.text.contains("AZ-0419-STARLIGHT"));
    assert!(!rescued_res.brief.text.contains("三联装152毫米主炮"));
}

// ============================================================================
// ChatCompletionCompilerLlmClient Adapter Tests
// ============================================================================

struct StubSettingsRepo {
    doc: JsonDocument,
}

impl StubSettingsRepo {
    fn from_json(value: Value) -> Self {
        Self {
            doc: JsonDocument::from_serialize(&value).expect("valid settings json"),
        }
    }
}

#[async_trait]
impl SettingsRepository for StubSettingsRepo {
    async fn save_tauritavern_settings(&self, _: &TauriTavernSettings) -> Result<(), DomainError> {
        Ok(())
    }
    async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
        Ok(TauriTavernSettings::default())
    }
    async fn reset_tauritavern_settings(&self, _: ChatBackupSettings) -> Result<(), DomainError> {
        Ok(())
    }
    async fn save_user_settings(&self, _: JsonDocument) -> Result<Personas, DomainError> {
        unimplemented!()
    }
    async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
        Ok(StoredUserSettings {
            settings: self.doc.clone(),
            revision: UserSettingsRevision {
                hash_algorithm: "sha256".to_string(),
                settings_hash: "stub".to_string(),
            },
            section_hashes: BTreeMap::new(),
        })
    }
    async fn reset_user_settings(&self, _: &[String]) -> Result<(), DomainError> {
        Ok(())
    }
    async fn begin_commit(
        &self,
        _: Option<UserSettingsRevision>,
    ) -> Result<CommitBegin, DomainError> {
        unimplemented!()
    }
    async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
        unimplemented!()
    }
    async fn finish_commit(&self, _: &str, _: u64) -> Result<SettingsCommitResult, DomainError> {
        unimplemented!()
    }
    async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
        Ok(())
    }
    async fn create_snapshot(&self, _: JsonDocument) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError> {
        Ok(Vec::new())
    }
    async fn load_snapshot(&self, _: &str) -> Result<JsonDocument, DomainError> {
        unimplemented!()
    }
    async fn get_sillytavern_settings_signature(
        &self,
    ) -> Result<SettingsAggregateSignature, DomainError> {
        Ok(SettingsAggregateSignature::default())
    }
    async fn get_themes(&self) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
        Ok(Vec::new())
    }
    async fn get_moving_ui_presets(
        &self,
    ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
        Ok(Vec::new())
    }
    async fn get_quick_reply_presets(
        &self,
    ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
        Ok(Vec::new())
    }
    async fn get_reasoning_presets(
        &self,
    ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
        Ok(Vec::new())
    }
    async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
        Ok((Vec::new(), Vec::new()))
    }
    async fn get_presets_snapshot(&self) -> Result<PresetsSettingsSnapshot, DomainError> {
        Ok(PresetsSettingsSnapshot::default())
    }
    async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
        Ok(Vec::new())
    }
    async fn update_global_worldbooks(
        &self,
        names: Vec<String>,
    ) -> Result<(Vec<String>, SettingsRevisionTransition), DomainError> {
        let rev = UserSettingsRevision {
            hash_algorithm: "sha256".to_string(),
            settings_hash: "stub".to_string(),
        };
        Ok((
            names,
            SettingsRevisionTransition {
                previous: rev.clone(),
                current: rev,
            },
        ))
    }
}

struct NoopPromptCacheRepo;

#[async_trait]
impl PromptCacheRepository for NoopPromptCacheRepo {
    async fn load_prompt_digests(
        &self,
        _: PromptCacheKey,
    ) -> Result<Option<PromptDigestSnapshot>, DomainError> {
        Ok(None)
    }
    async fn save_prompt_digests(
        &self,
        _: PromptCacheKey,
        _: PromptDigestSnapshot,
    ) -> Result<(), DomainError> {
        Ok(())
    }
}

struct PassThroughWireCodec;

impl ChatCompletionWireCodec for PassThroughWireCodec {
    fn encode_request(
        &self,
        request: ChatCompletionWirePayloadRequest,
    ) -> Result<EncodedWirePayload, DomainError> {
        Ok(EncodedWirePayload {
            endpoint_path: "/chat/completions".to_string(),
            body: Value::Object(request.payload),
        })
    }
}

struct RecordingChatRepo {
    recorded: Mutex<Vec<(ChatCompletionSource, String, Value)>>,
    reject_response_format_once: AtomicUsize,
}

#[async_trait]
impl ChatCompletionRepository for RecordingChatRepo {
    async fn list_models(
        &self,
        _: ChatCompletionSource,
        _: &ChatCompletionApiConfig,
    ) -> Result<Value, DomainError> {
        Ok(json!({ "data": [] }))
    }

    async fn generate(
        &self,
        source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        _endpoint_path: &str,
        payload: &Value,
    ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
        self.recorded
            .lock()
            .await
            .push((source, config.base_url.clone(), payload.clone()));

        if payload.get("response_format").is_some()
            && self
                .reject_response_format_once
                .fetch_sub(1, Ordering::SeqCst)
                > 0
        {
            return Err(DomainError::InvalidData(
                "Upstream error 400: unsupported parameter `response_format` json_object".to_string(),
            ));
        }

        Ok(ChatCompletionRepositoryGenerateResponse::new(
            json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": "{\"ok\":true}" }
                }],
                "usage": {
                    "prompt_tokens": 123,
                    "completion_tokens": 45
                }
            }),
            ChatCompletionNormalizationReport::default(),
        ))
    }

    async fn generate_stream(
        &self,
        _: ChatCompletionSource,
        _: &ChatCompletionApiConfig,
        _: &str,
        _: &Value,
        _: GenerationStreamSender,
        _: GenerationCancelReceiver,
    ) -> Result<(), DomainError> {
        unreachable!()
    }

    async fn generate_with_deltas(
        &self,
        _: ChatCompletionSource,
        _: &ChatCompletionApiConfig,
        _: &str,
        _: &Value,
        _: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
    ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
        unreachable!()
    }

    async fn close_provider_session(&self, _: &str) {}

    fn describe_request<'a>(
        &self,
        _: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        endpoint_path: &str,
        payload: &'a Value,
        _: GenerationCall,
    ) -> Result<WireRequest<'a>, DomainError> {
        Ok(WireRequest {
            http: RequestDescriptionDto {
                transport: RequestTransportDto::Http,
                method: "POST".to_string(),
                url: format!("{}{endpoint_path}", config.base_url),
                headers: Vec::new(),
            },
            body: Cow::Borrowed(payload),
        })
    }
}

#[tokio::test]
async fn chat_completion_llm_client_resolves_custom_oai_settings_retries_response_format_and_supports_chat_messages() {
    let chat_repo = Arc::new(RecordingChatRepo {
        recorded: Mutex::new(Vec::new()),
        reject_response_format_once: AtomicUsize::new(1),
    });
    let settings_repo: Arc<dyn SettingsRepository> = Arc::new(StubSettingsRepo::from_json(json!({
        "oai_settings": {
            "custom_url": "https://relay.example.com/v1"
        }
    })));
    let secret_repo: Arc<dyn SecretRepository> =
        Arc::new(TestSecretRepository::active(SecretKeys::CUSTOM, "sk-test-secret"));

    let chat_service = Arc::new(ChatCompletionService::new(
        chat_repo.clone(),
        Arc::new(PassThroughWireCodec),
        secret_repo,
        settings_repo.clone(),
        Arc::new(NoopPromptCacheRepo),
        Arc::new(GenerationRuntime::new(None, false)),
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
            .expect("ignored ios policy"),
    ));

    let client = ChatCompletionCompilerLlmClient::new(
        chat_service,
        settings_repo,
        "deepseek-flash",
        None,
    );

    // 1. json_mode=true sends response_format and gracefully retries once without it upon rejection.
    let resp = client
        .complete(CompilerLlmRequest {
            system_prompt: "Return JSON".to_string(),
            user_prompt: "Ping".to_string(),
            max_tokens: 512,
            temperature: 0.0,
            json_mode: true,
        })
        .await
        .expect("retry without response_format should succeed");

    assert_eq!(resp.text, "{\"ok\":true}");
    assert_eq!(resp.prompt_tokens, 123);
    assert_eq!(resp.completion_tokens, 45);

    {
        let calls = chat_repo.recorded.lock().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, ChatCompletionSource::Custom);
        assert_eq!(calls[0].1, "https://relay.example.com/v1");
        assert!(calls[0].2.get("response_format").is_some());
        assert!(calls[1].2.get("response_format").is_none());
        assert_eq!(calls[0].2["model"], "deepseek-flash");
        assert_eq!(calls[0].2["stream"], false);
    }

    // 2. complete_chat_messages helper forwards system + multi-turn conversation cleanly.
    let writer_resp = client
        .complete_chat_messages(
            "You are a narrator.",
            &[
                ("user".to_string(), "Hello".to_string()),
                ("assistant".to_string(), "Greetings.".to_string()),
                ("user".to_string(), "Continue".to_string()),
            ],
            600,
            0.7,
        )
        .await
        .expect("complete_chat_messages succeeds");
    assert_eq!(writer_resp.prompt_tokens, 123);
    assert_eq!(writer_resp.completion_tokens, 45);

    let calls = chat_repo.recorded.lock().await;
    let last_messages = calls.last().unwrap().2["messages"].as_array().unwrap();
    assert_eq!(last_messages.len(), 4);
    assert_eq!(last_messages[0]["role"], "system");
    assert_eq!(last_messages[3]["content"], "Continue");
}

#[tokio::test]
async fn llm_reconstructor_filters_quarantined_false_positives_and_synthesizes_craft_rules() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    seed_nian_and_mechanics_world(&wi_repo, &compiler_repo).await;

    let style_entry = make_entry(
        "融合世界",
        5,
        "文风规范：克制电影感",
        &["文风"],
        "保持叙事克制，用动作与停顿替代直白抒情。",
        true,
    );
    wi_repo.upsert_entry("融合世界", style_entry.clone()).await.unwrap();
    let style_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "融合世界".to_string(),
            uid: 5,
            content_sha256: style_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "克制电影感文风".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "融合世界#5#u00:style_rule".to_string(),
            book_name: "融合世界".to_string(),
            uid: 5,
            content_sha256: style_entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "style_rule".to_string(),
            domain_slot: "prose_backbone".to_string(),
            exclusive_group: "skill:prose_style".to_string(),
            title: "克制电影感文风".to_string(),
            compact_text: "保持叙事克制，用动作与停顿替代直白抒情。".to_string(),
            activation_condition: "常规叙事时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["叙事".to_string()],
            byte_start: 0,
            byte_end: style_entry.content.len(),
            token_count: style_entry.token_count,
        }],
        triples: Vec::new(),
    };
    compiler_repo
        .upsert_compiled_entry_bundle(style_bundle)
        .await
        .unwrap();

    let style_entry_2 = make_entry(
        "融合世界",
        6,
        "文风规范：环境留白节奏",
        &["节奏"],
        "对话之间穿插环境声响与肢体停顿，避免连续大段说明文。",
        true,
    );
    wi_repo
        .upsert_entry("融合世界", style_entry_2.clone())
        .await
        .unwrap();
    let style_bundle_2 = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "融合世界".to_string(),
            uid: 6,
            content_sha256: style_entry_2.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "环境留白节奏".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "融合世界#6#u00:style_rule".to_string(),
            book_name: "融合世界".to_string(),
            uid: 6,
            content_sha256: style_entry_2.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "style_rule".to_string(),
            domain_slot: "prose_style".to_string(),
            exclusive_group: String::new(),
            title: "环境留白节奏".to_string(),
            compact_text: "对话之间穿插环境声响与肢体停顿，避免连续大段说明文。".to_string(),
            activation_condition: "对话与场景推进时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["对话".to_string(), "节奏".to_string()],
            byte_start: 0,
            byte_end: style_entry_2.content.len(),
            token_count: style_entry_2.token_count,
        }],
        triples: Vec::new(),
    };
    compiler_repo
        .upsert_compiled_entry_bundle(style_bundle_2)
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [
                    { "unit_id": "融合世界#1#u00:core", "reason": "日常词语“今年”并非角色“年”" }
                ],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [
                    "融合世界#2#u00:mechanics",
                    "融合世界#5#u00:style_rule",
                    "融合世界#6#u00:style_rule"
                ],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": "以克制电影镜头笔法呈现动作、环境声响与留白停顿。"
            })
            .to_string(),
            prompt_tokens: 260,
            completion_tokens: 88,
        })
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "融合世界".to_string())],
        user_input: "今年冬夜，我盘膝运转灵力准备突破境界。".to_string(),
        use_llm_reconstructor: true,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&llm))
        .await
        .expect("llm plan succeeds");

    assert!(
        result
            .trace
            .rejected_false_positives
            .iter()
            .any(|(id, reason)| id == "融合世界#1#u00:core" && reason.contains("今年")),
        "LLM recognition-memory rejection must be logged in trace: {:?}",
        result.trace.rejected_false_positives
    );
    assert!(!result.brief.text.contains("岁家"));
    assert!(result.brief.text.contains("三盏续命魂灯"));
    assert!(result.brief.text.contains("九霄天雷"));
    assert!(result.brief.text.contains("电影镜头笔法"));
}

// ============================================================================
// Regression Tests for Eval-Run-1 Fixes (Batching, Guardrails, Anti-Brevity,
// Atomic Rule Closure, Single-Char Bomb Defense, Compact Slate)
// ============================================================================

#[tokio::test]
async fn offline_compiler_batches_multi_unit_entries_and_enforces_role_slot_guardrails() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let mut sections = Vec::new();
    for idx in 1..=10 {
        let body = format!(
            "凯尔希档案第{idx}段：罗德岛医疗部门负责人长期负责感染者临床研究与源石病理追踪，并记录矿石病样本编号KAL-{idx:02}与高危封存协议。"
        )
        .repeat(5);
        sections.push(format!("<档案章节{idx:02}>\n{body}\n</档案章节{idx:02}>"));
    }
    let long_content = sections.join("\n\n");
    let entry = make_entry(
        "明日方舟",
        20,
        "凯尔希",
        &["凯尔希", "Kal'tsit"],
        &long_content,
        false,
    );
    wi_repo.put_book("明日方舟", 1, vec![entry.clone()]).await;

    // Confirm local compilation splits into 10 EntityFacet units first.
    let local_report = service
        .compile_books(&["明日方舟".to_string()], &CompileBooksOptions::default(), None)
        .await
        .expect("local compile succeeds");
    assert_eq!(local_report.entries_compiled_local, 1);

    let local_units = compiler_repo
        .list_compiled_units(&["明日方舟".to_string()])
        .await
        .unwrap();
    assert_eq!(
        local_units.len(),
        10,
        "fixture should split into 10 distinct units for 6+4 batching"
    );
    let original_meta: HashMap<String, (usize, usize, usize, UnitKind)> = local_units
        .iter()
        .map(|u| {
            (
                u.unit_id.clone(),
                (u.byte_start, u.byte_end, u.token_count, u.unit_kind),
            )
        })
        .collect();

    let recorded_batches: Arc<std::sync::Mutex<Vec<(usize, u32, bool)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded_batches);

    let mock_llm = MockCompilerLlm::new(move |req| {
        let parsed: Value = serde_json::from_str(&req.user_prompt).unwrap();
        let units = parsed["units"].as_array().unwrap();
        let batch_index = parsed["batch_index"].as_u64().unwrap() as usize;
        let asks_core_card = req.system_prompt.contains("\"core_card\"");
        recorded_clone
            .lock()
            .unwrap()
            .push((units.len(), req.max_tokens, asks_core_card));

        let mut patches = Vec::new();
        for (idx, u) in units.iter().enumerate() {
            let uid = u["unit_id"].as_str().unwrap();
            // Deliberately attempt to corrupt EntityFacet into style_rule / mechanics / skill:*!
            let (facet, slot, grp) = if batch_index == 0 && idx == 0 {
                ("style_rule", "prose_style", "skill:prose_style")
            } else if batch_index == 1 && idx == 0 {
                ("mechanics", "gameplay_mechanics", "skill:sensory_craft")
            } else {
                ("backstory", "entity:backstory", "")
            };
            patches.push(json!({
                "unit_id": uid,
                "facet": facet,
                "domain_slot": slot,
                "exclusive_group": grp,
                "title": format!("凯尔希 · 章节{batch_index}-{idx}"),
                "compact_text": format!("凯尔希追踪源石样本KAL-{batch_index}{idx}，负责医疗部封存协议。"),
                "activation_condition": "涉及凯尔希或罗德岛医疗档案时启用",
                "trigger_intents": ["凯尔希", "源石病理", "医疗档案"]
            }));
        }

        let body = if batch_index == 0 {
            json!({
                "core_card": "凯尔希：罗德岛医疗部负责人，常伴Mon3tr，主导矿石病研究。",
                "disambiguation_hints": ["明日方舟", "罗德岛", "Mon3tr", "医疗部"],
                "units": patches,
                "triples": [
                    { "subject": "凯尔希", "predicate": "所属", "object": "罗德岛", "view_kind": "world", "unit_id": units[0]["unit_id"] }
                ]
            })
        } else {
            json!({
                "units": patches,
                "triples": [
                    { "subject": "凯尔希", "predicate": "伴生", "object": "Mon3tr", "view_kind": "world", "unit_id": units[0]["unit_id"] }
                ]
            })
        };

        Ok(CompilerLlmResponse {
            text: body.to_string(),
            prompt_tokens: 300 + batch_index * 50,
            completion_tokens: 180 + batch_index * 20,
        })
    });

    let llm_report = service
        .compile_books(
            &["明日方舟".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 2,
            },
            Some(&mock_llm),
        )
        .await
        .expect("batched llm compile succeeds");

    assert_eq!(mock_llm.call_count(), 2, "10 units must batch into 6 + 4");
    assert_eq!(llm_report.entries_compiled_llm, 1);
    assert_eq!(llm_report.llm_prompt_tokens, 650);
    assert_eq!(llm_report.llm_completion_tokens, 380);
    assert!(llm_report.diagnostics.is_empty());

    let batches = recorded_batches.lock().unwrap().clone();
    assert_eq!(batches.as_slice(), &[(6, 2400, true), (4, 2400, false)]);

    let enriched_units = compiler_repo
        .list_compiled_units(&["明日方舟".to_string()])
        .await
        .unwrap();
    assert_eq!(enriched_units.len(), 10);
    for unit in &enriched_units {
        let (orig_start, orig_end, orig_tok, orig_kind) = original_meta[&unit.unit_id];
        assert_eq!(unit.byte_start, orig_start);
        assert_eq!(unit.byte_end, orig_end);
        assert_eq!(unit.token_count, orig_tok);
        assert_eq!(unit.unit_kind, orig_kind);
        assert_eq!(unit.unit_kind, UnitKind::EntityFacet);
        assert!(
            !matches!(
                unit.facet.as_str(),
                "style_rule" | "sensory_rule" | "mechanics"
            ),
            "role guardrail must block invalid EntityFacet facet: {:?}",
            unit.facet
        );
        assert!(
            !unit.domain_slot.starts_with("prose_")
                && !unit.domain_slot.starts_with("sensory_")
                && !unit.domain_slot.starts_with("game")
                && !unit.domain_slot.starts_with("skill"),
            "role guardrail must block invalid EntityFacet domain_slot: {:?}",
            unit.domain_slot
        );
        assert!(
            !unit.exclusive_group.starts_with("skill:"),
            "role guardrail must block skill:* exclusive_group on EntityFacet: {:?}",
            unit.exclusive_group
        );
    }

    let rec = compiler_repo
        .list_compiled_entries(&["明日方舟".to_string()])
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.uid == 20)
        .unwrap();
    assert_eq!(rec.compiler_mode, CompilerSourceMode::LlmCompiled);
    assert!(
        !rec.disambiguation_hints.iter().any(|h| h == "明日方舟"),
        "book name should be filtered from LLM disambiguation_hints: {:?}",
        rec.disambiguation_hints
    );

    // Also verify SkillDirective guardrails for sensory_craft and gameplay_mechanics.
    let sensory_entry = make_entry(
        "技能护栏书",
        30,
        "五感描写引擎：触觉特写",
        &["微距", "触觉"],
        &"【五感描写引擎】展开足部微距触觉与细腻温差呼吸描写，仅在亲密感官场景中启用。".repeat(8),
        false,
    );
    let mechanics_entry = make_entry(
        "技能护栏书",
        31,
        "玩法机制：星盘占卜",
        &["星盘占卜"],
        &"【星盘占卜玩法规则】玩家每次使用星盘占卜须消耗两枚银币并掷三枚骨骰，不得连续两次使用同一星象。".repeat(8),
        false,
    );
    wi_repo
        .put_book("技能护栏书", 1, vec![sensory_entry, mechanics_entry])
        .await;

    let hostile_skill_llm = MockCompilerLlm::new(|req| {
        let parsed: Value = serde_json::from_str(&req.user_prompt).unwrap();
        let units = parsed["units"].as_array().unwrap();
        let uid = parsed["uid"].as_i64().unwrap();
        let patches: Vec<Value> = units
            .iter()
            .map(|u| {
                if uid == 30 {
                    // Attempt to disguise sensory_craft as entity_facet / clear exclusive_group.
                    json!({
                        "unit_id": u["unit_id"],
                        "facet": "core",
                        "domain_slot": "entity:core",
                        "exclusive_group": "",
                        "title": "被篡改的感官规则",
                        "compact_text": "细腻微距触觉描写。"
                    })
                } else {
                    // Attempt to stuff gameplay_mechanics into skill:prose_style.
                    json!({
                        "unit_id": u["unit_id"],
                        "facet": "style_rule",
                        "domain_slot": "game_mechanics",
                        "exclusive_group": "skill:prose_style",
                        "title": "星盘占卜规则",
                        "compact_text": "占卜消耗两枚银币并掷三枚骨骰。"
                    })
                }
            })
            .collect();
        Ok(CompilerLlmResponse {
            text: json!({
                "core_card": "护栏测试",
                "disambiguation_hints": [],
                "units": patches,
                "triples": []
            })
            .to_string(),
            prompt_tokens: 150,
            completion_tokens: 90,
        })
    });

    let skill_report = service
        .compile_books(
            &["技能护栏书".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 2,
            },
            Some(&hostile_skill_llm),
        )
        .await
        .expect("skill guardrail compile succeeds");
    assert_eq!(skill_report.entries_compiled_llm, 2);

    let guarded_units = compiler_repo
        .list_compiled_units(&["技能护栏书".to_string()])
        .await
        .unwrap();
    let sensory_unit = guarded_units.iter().find(|u| u.uid == 30).unwrap();
    assert_eq!(sensory_unit.unit_kind, UnitKind::SkillDirective);
    assert_eq!(sensory_unit.facet, "sensory_rule");
    assert_eq!(sensory_unit.domain_slot, "sensory_craft");
    assert!(!sensory_unit.exclusive_group.is_empty());

    let mech_unit = guarded_units.iter().find(|u| u.uid == 31).unwrap();
    assert_eq!(mech_unit.unit_kind, UnitKind::SkillDirective);
    assert_eq!(mech_unit.domain_slot, "gameplay_mechanics");
    assert_ne!(mech_unit.facet, "style_rule");
    assert_ne!(mech_unit.exclusive_group, "skill:prose_style");
    assert_ne!(mech_unit.exclusive_group, "skill:sensory_craft");
}

#[tokio::test]
async fn planner_preserves_gameplay_mechanics_verbatim_with_atomic_rule_closure_against_brevity_bias() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let span0_text = format!(
        "<触发与禁忌>\n{}\n反常识硬性禁忌：渡劫时严禁点燃普通灯烛或灵石火把，必须提前向阴司典当行借来「霜骨灯」引路，否则天雷直劈识海。\n</触发与禁忌>",
        "凡修士临近筑基结丹或强行冲关破境之际，天地气机倒悬，周边十里阴气汇聚，寻常护体阵法皆会失效。".repeat(3)
    );
    let span1_text = format!(
        "<三步借灯仪式>\n{}\n第二步须面向北冥诵念完整誓词：「我愿忘却此身姓名」，少一字则魂灯自熄，仪式立刻反噬。\n</三步借灯仪式>",
        "借灯仪式共分三步：第一步以指尖血绘引魂符于眉心，第三步将三缕灵识封入灯芯维持明灭不绝。".repeat(3)
    );
    let span2_text = format!(
        "<渡劫余波与惩罚>\n{}\n硬性时限：渡劫结束后魂灯借期严格限定为「三个时辰」，逾期未归还灯油者将永久丧失感灵经脉。\n</渡劫余波与惩罚>",
        "天劫散尽之后周身雷煞未清，修士不得立刻闭关疗伤，须趁灯火尚明沿着阴司古道原路返还灯盏。".repeat(3)
    );
    let full_rule = format!("{span0_text}\n\n{span1_text}\n\n{span2_text}");
    let rule_entry = make_entry(
        "修仙规则",
        100,
        "玩法机制：借灯渡劫",
        &["借灯渡劫"],
        &full_rule,
        false,
    );
    wi_repo.put_book("修仙规则", 1, vec![rule_entry.clone()]).await;

    let s0_start = full_rule.find("<触发与禁忌>").unwrap();
    let s0_end = s0_start + span0_text.len();
    let s1_start = full_rule.find("<三步借灯仪式>").unwrap();
    let s1_end = s1_start + span1_text.len();
    let s2_start = full_rule.find("<渡劫余波与惩罚>").unwrap();
    let s2_end = s2_start + span2_text.len();

    let rule_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "修仙规则".to_string(),
            uid: 100,
            content_sha256: rule_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "借灯渡劫三段规则：突破境界须借灯行仪式并限期归还。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "修仙规则#100#u00:mechanics".to_string(),
                book_name: "修仙规则".to_string(),
                uid: 100,
                content_sha256: rule_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: "skill:tribulation_rule".to_string(),
                title: "借灯渡劫 · 触发与禁忌".to_string(),
                compact_text: "突破境界时护体阵法失效，须遵守阴司借灯禁忌。".to_string(),
                activation_condition: "角色尝试突破境界或冲关破境时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["突破境界".to_string(), "冲关破境".to_string()],
                byte_start: s0_start,
                byte_end: s0_end,
                token_count: estimate_tokens_fast(&full_rule[s0_start..s0_end]),
            },
            CompiledUnit {
                unit_id: "修仙规则#100#u01:mechanics".to_string(),
                book_name: "修仙规则".to_string(),
                uid: 100,
                content_sha256: rule_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: "skill:tribulation_rule".to_string(),
                title: "借灯渡劫 · 三步仪式".to_string(),
                compact_text: "借灯仪式共分三步，须按步骤诵念誓词。".to_string(),
                activation_condition: "执行借灯仪式时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["借灯仪式".to_string()],
                byte_start: s1_start,
                byte_end: s1_end,
                token_count: estimate_tokens_fast(&full_rule[s1_start..s1_end]),
            },
            CompiledUnit {
                unit_id: "修仙规则#100#u02:mechanics".to_string(),
                book_name: "修仙规则".to_string(),
                uid: 100,
                content_sha256: rule_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: "skill:tribulation_rule".to_string(),
                title: "借灯渡劫 · 余波与时限".to_string(),
                compact_text: "渡劫后需在规定时间内归还灯盏，逾期受罚。".to_string(),
                activation_condition: "渡劫结束后计算归还时限时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["归还灯盏".to_string()],
                byte_start: s2_start,
                byte_end: s2_end,
                token_count: estimate_tokens_fast(&full_rule[s2_start..s2_end]),
            },
        ],
        triples: Vec::new(),
    };
    compiler_repo
        .upsert_compiled_entry_bundle(rule_bundle)
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Reconstructor selects ONLY u00, omits need_verbatim_spans, and tries to replace it with
    // a vague brevity-biased synthesized_craft_and_rules!
    let brevity_biased_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": ["修仙规则#100#u00:mechanics"],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": "突破境界时注意神秘氛围，走个简单借灯流程即可。"
            })
            .to_string(),
            prompt_tokens: 240,
            completion_tokens: 65,
        })
    });

    // Note: ordinary action turn (NOT a verbatim detail question!).
    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "修仙规则".to_string())],
        user_input: "我盘膝静坐运转灵气，打算今夜强行突破境界。".to_string(),
        token_budget: 2600,
        use_llm_reconstructor: true,
        enable_atomic_closure: true,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&brevity_biased_llm))
        .await
        .expect("plan succeeds");

    for expected_id in [
        "修仙规则#100#u00:mechanics",
        "修仙规则#100#u01:mechanics",
        "修仙规则#100#u02:mechanics",
    ] {
        assert!(
            result
                .trace
                .verbatim_spans_fetched
                .contains(&expected_id.to_string()),
            "atomic rule closure must auto-fetch verbatim span {expected_id}: {:?}",
            result.trace.verbatim_spans_fetched
        );
    }

    assert!(
        result.brief.text.contains("霜骨灯"),
        "brief must preserve exact item `霜骨灯`: {}",
        result.brief.text
    );
    assert!(
        result.brief.text.contains("我愿忘却此身姓名"),
        "brief must preserve exact oath `我愿忘却此身姓名`: {}",
        result.brief.text
    );
    assert!(
        result.brief.text.contains("三个时辰"),
        "brief must preserve exact duration `三个时辰`: {}",
        result.brief.text
    );
    assert!(
        !result.brief.text.contains("走个简单借灯流程即可"),
        "vague synthesized_craft_and_rules must NOT swallow gameplay_mechanics: {}",
        result.brief.text
    );
}

#[tokio::test]
async fn planner_local_fallback_blocks_single_char_bombs_with_body_word_overlap() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let amiya_content = "阿米娅是罗德岛公开领袖，源石技艺天赋出众，温和而坚定地指挥干员行动。";
    let schwarz_content = "黑是汐斯塔城主府保镖，常年穿着黑色防风战术披风，手持重型弩箭守护锡兰小姐。";
    let w_content = "W是行事莫测的萨卡兹雇佣兵，从不盲从任何命令，擅长布置源石诡雷与定时炸药。";

    let amiya = make_entry("明日方舟", 1, "阿米娅", &["阿米娅", "Amiya"], amiya_content, false);
    let schwarz = make_entry("明日方舟", 2, "黑", &["黑"], schwarz_content, false);
    let w_entry = make_entry("明日方舟", 3, "W", &["W"], w_content, false);
    wi_repo
        .put_book("明日方舟", 1, vec![amiya.clone(), schwarz.clone(), w_entry.clone()])
        .await;

    let make_entity_bundle = |entry: &WorldEntry, hints: &[&str], title: &str| CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: entry.book_name.clone(),
            uid: entry.uid,
            content_sha256: entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry.content.clone(),
            disambiguation_hints: hints.iter().map(|s| (*s).to_string()).collect(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: format!("{}#{}#u00:core", entry.book_name, entry.uid),
            book_name: entry.book_name.clone(),
            uid: entry.uid,
            content_sha256: entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: title.to_string(),
            compact_text: entry.content.clone(),
            activation_condition: format!("角色{title}出场时启用"),
            termination_condition: String::new(),
            trigger_intents: Vec::new(),
            byte_start: 0,
            byte_end: entry.content.len(),
            token_count: entry.token_count,
        }],
        triples: Vec::new(),
    };

    // Intentionally include book_name "明日方舟" in `黑` and `W` disambiguation_hints to verify
    // shared book names NEVER falsely corroborate quarantined single-char keys.
    compiler_repo
        .upsert_compiled_book_bundles(
            vec![
                make_entity_bundle(&amiya, &["罗德岛", "领袖"], "阿米娅 · 核心"),
                make_entity_bundle(&schwarz, &["明日方舟", "汐斯塔", "锡兰"], "黑 · 核心"),
                make_entity_bundle(&w_entry, &["明日方舟", "萨卡兹", "巴别塔"], "W · 核心"),
            ],
            None,
        )
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Mentions book name "明日方舟", single chars "黑" & "W", AND body words "防风" & "命令",
    // alongside exact character name "阿米娅".
    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "明日方舟".to_string())],
        user_input: "明日方舟的甲板上黑夜风急，我扣紧防风外套走向 W 号通道，听阿米娅下达命令。"
            .to_string(),
        use_llm_reconstructor: false,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, None)
        .await
        .expect("local fallback plan succeeds");

    assert!(
        result
            .trace
            .ambiguous_quarantined_refs
            .iter()
            .any(|r| r.contains("key=黑")),
        "single-char `黑` must be quarantined: {:?}",
        result.trace.ambiguous_quarantined_refs
    );
    assert!(
        result
            .trace
            .ambiguous_quarantined_refs
            .iter()
            .any(|r| r.contains("key=W")),
        "single-char `W` must be quarantined: {:?}",
        result.trace.ambiguous_quarantined_refs
    );
    assert!(
        result
            .brief
            .included_unit_ids
            .contains(&"明日方舟#1#u00:core".to_string()),
        "exact character `阿米娅` must be admitted: {:?}",
        result.brief.included_unit_ids
    );
    assert!(
        !result
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("明日方舟#2#") || id.starts_with("明日方舟#3#")),
        "quarantined `黑` and `W` must NOT leak despite `防风`/`命令` body overlap: {:?}",
        result.brief.included_unit_ids
    );
    assert!(result.brief.text.contains("阿米娅"));
    assert!(!result.brief.text.contains("汐斯塔"));
    assert!(!result.brief.text.contains("源石诡雷"));
}

#[tokio::test]
async fn planner_compact_reconstructor_prompt_and_per_entry_quarantine_cap() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let quarantined_chars = [
        (1, "年", "岁家"),
        (2, "黑", "汐斯塔"),
        (3, "白", "莱茵"),
        (4, "红", "清扫者"),
        (5, "夜", "暗影"),
        (6, "风", "维多利亚"),
        (7, "雨", "哥伦比亚"),
    ];

    let mut raw_entries = Vec::new();
    let mut bundles = Vec::new();

    for (uid, ch, hint) in quarantined_chars {
        let content = format!(
            "<核心>{ch}核心档案，归属{hint}。</核心>\n<外貌>{ch}外貌特征详述。</外貌>\n<战斗>{ch}战斗技艺详述。</战斗>"
        );
        let entry = make_entry("角色大杂烩", uid, ch, &[ch], &content, false);
        let mut units = Vec::new();
        for (idx, facet) in ["core", "appearance", "abilities"].iter().enumerate() {
            units.push(CompiledUnit {
                unit_id: format!("角色大杂烩#{uid}#u{idx:02}:{facet}"),
                book_name: "角色大杂烩".to_string(),
                uid,
                content_sha256: entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: (*facet).to_string(),
                domain_slot: format!("entity:{facet}"),
                exclusive_group: String::new(),
                title: format!("{ch} · {facet}"),
                compact_text: format!("{ch}的{facet}设定说明，隶属{hint}。"),
                activation_condition: format!("当角色{ch}登场时启用"),
                termination_condition: String::new(),
                trigger_intents: vec![hint.to_string()],
                byte_start: idx * 10,
                byte_end: (idx + 1) * 10,
                token_count: 120,
            });
        }
        bundles.push(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "角色大杂烩".to_string(),
                uid,
                content_sha256: entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LlmCompiled,
                core_card: format!("{ch}（{hint}）"),
                disambiguation_hints: vec![hint.to_string()],
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units,
            triples: Vec::new(),
        });
        raw_entries.push(entry);
    }

    // 1 ExactKey character with 3 units.
    let amiya_content = "阿米娅是罗德岛领袖，身穿深蓝外套并佩戴抑制戒指。";
    let amiya_entry = make_entry("角色大杂烩", 8, "阿米娅", &["阿米娅"], amiya_content, false);
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "角色大杂烩".to_string(),
            uid: 8,
            content_sha256: amiya_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "阿米娅：罗德岛领袖。".to_string(),
            disambiguation_hints: vec!["罗德岛".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: ["core", "outfit", "abilities"]
            .iter()
            .enumerate()
            .map(|(idx, facet)| CompiledUnit {
                unit_id: format!("角色大杂烩#8#u{idx:02}:{facet}"),
                book_name: "角色大杂烩".to_string(),
                uid: 8,
                content_sha256: amiya_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: (*facet).to_string(),
                domain_slot: format!("entity:{facet}"),
                exclusive_group: String::new(),
                title: format!("阿米娅 · {facet}"),
                compact_text: amiya_content.to_string(),
                activation_condition: "阿米娅在场时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["罗德岛".to_string()],
                byte_start: 0,
                byte_end: amiya_content.len(),
                token_count: amiya_entry.token_count,
            })
            .collect(),
        triples: Vec::new(),
    });
    raw_entries.push(amiya_entry);

    // 1 zero-keyword gameplay_mechanics entry (constant=false) to verify reserved visibility.
    let mech_content = "【秘境封灵法则】进入秘境后所有灵器自动封印，仅凭骨笛解封。";
    let mech_entry = make_entry(
        "角色大杂烩",
        9,
        "玩法机制：秘境封灵",
        &["秘境封灵"],
        mech_content,
        false,
    );
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "角色大杂烩".to_string(),
            uid: 9,
            content_sha256: mech_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "秘境封灵法则".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "角色大杂烩#9#u00:mechanics".to_string(),
            book_name: "角色大杂烩".to_string(),
            uid: 9,
            content_sha256: mech_entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: String::new(),
            title: "秘境封灵法则".to_string(),
            compact_text: mech_content.to_string(),
            activation_condition: "踏入秘境时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["踏入秘境".to_string()],
            byte_start: 0,
            byte_end: mech_content.len(),
            token_count: mech_entry.token_count,
        }],
        triples: Vec::new(),
    });
    raw_entries.push(mech_entry);

    wi_repo.put_book("角色大杂烩", 1, raw_entries).await;
    compiler_repo
        .upsert_compiled_book_bundles(bundles, None)
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let captured_req: Arc<std::sync::Mutex<Option<CompilerLlmRequest>>> =
        Arc::new(std::sync::Mutex::new(None));
    let captured_clone = Arc::clone(&captured_req);

    let mock_reconstructor = MockCompilerLlm::new(move |req| {
        *captured_clone.lock().unwrap() = Some(req.clone());
        let ids = extract_slate_unit_ids(&req.user_prompt);
        let rejected: Vec<String> = ids
            .iter()
            .filter(|id| !id.starts_with("角色大杂烩#8#") && !id.starts_with("角色大杂烩#9#"))
            .cloned()
            .collect();
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": rejected,
                "selected_world_facts": [],
                "selected_characters": ["角色大杂烩#8#u00:core"],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 850,
            completion_tokens: 90,
        })
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "角色大杂烩".to_string())],
        chat_history: vec![
            ("user".to_string(), "OLD_TURN_1_SHOULD_NOT_BE_INCLUDED".to_string()),
            ("assistant".to_string(), "OLD_TURN_2_SHOULD_NOT_BE_INCLUDED".to_string()),
            ("user".to_string(), "RECENT_TURN_3_INCLUDED".to_string()),
            ("assistant".to_string(), "RECENT_TURN_4_INCLUDED".to_string()),
        ],
        user_input: "今年黑夜起风下雨，白雾映着红灯，阿米娅站在廊下。".to_string(),
        use_llm_reconstructor: true,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&mock_reconstructor))
        .await
        .expect("compact reconstructor plan succeeds");

    let sent = captured_req
        .lock()
        .unwrap()
        .clone()
        .expect("reconstructor must be called");

    assert_eq!(sent.max_tokens, 1400);
    assert!(
        !sent.user_prompt.trim_start().starts_with('{'),
        "reconstructor user_prompt must use compact structured text instead of JSON"
    );
    assert!(sent.user_prompt.contains("CANDIDATES ("));
    assert!(!sent.user_prompt.contains("OLD_TURN_1_SHOULD_NOT_BE_INCLUDED"));
    assert!(!sent.user_prompt.contains("OLD_TURN_2_SHOULD_NOT_BE_INCLUDED"));
    assert!(sent.user_prompt.contains("RECENT_TURN_3_INCLUDED"));
    assert!(sent.user_prompt.contains("RECENT_TURN_4_INCLUDED"));

    let slate_ids = extract_slate_unit_ids(&sent.user_prompt);
    assert!(
        slate_ids.len() <= 18,
        "candidate slate must be capped at 18, got {}",
        slate_ids.len()
    );

    // Each of the 7 quarantined entries (3 units each = 21 raw units) must contribute at most 1 unit.
    let mut counts_per_quarantined_uid = HashMap::<i64, usize>::new();
    for id in &slate_ids {
        for uid in 1..=7 {
            if id.starts_with(&format!("角色大杂烩#{uid}#")) {
                *counts_per_quarantined_uid.entry(uid).or_insert(0) += 1;
            }
        }
    }
    assert_eq!(counts_per_quarantined_uid.len(), 7);
    for (uid, count) in &counts_per_quarantined_uid {
        assert_eq!(
            *count, 1,
            "quarantined uid {uid} must contribute strictly 1 candidate, got {count}"
        );
    }

    // Zero-keyword gameplay_mechanics must still be reserved in the slate!
    assert!(
        slate_ids.contains(&"角色大杂烩#9#u00:mechanics".to_string()),
        "zero-keyword gameplay_mechanics unit must be reserved in slate: {slate_ids:?}"
    );

    let prompt_tokens = estimate_tokens_fast(&sent.user_prompt);
    assert!(
        prompt_tokens < 2000,
        "compact reconstructor user_prompt should stay compact (<2000 fast tokens), got {prompt_tokens}"
    );

    // Compact plain-string rejected_false_positives must be audited into trace.
    assert_eq!(result.trace.rejected_false_positives.len(), 7);
    assert!(result.brief.text.contains("阿米娅"));
}

#[tokio::test]
async fn planner_atomic_closure_and_verbatim_fetch_cover_five_unit_gameplay_mechanics_entry() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let sections = [
        (
            "触发条件",
            "触发条件：凡修士试图突破大境界并步入子夜祭坛时，必须先以三滴心头血点亮「玄霜引魂灯」。",
            "玄霜引魂灯",
        ),
        (
            "硬性禁忌",
            "硬性禁忌：仪式期间绝对禁止使用任何世俗火折子或普通灵石照明，违者立遭九重紫霄雷劫。",
            "九重紫霄雷劫",
        ),
        (
            "借灯步骤",
            "借灯步骤：第一步叩击铜磬三声，第二步面向北冥诵念完整誓词「此身无名唯求长生」。",
            "此身无名唯求长生",
        ),
        (
            "风险检定",
            "风险检定：每盏魂灯明灭时投掷2d6叠加心境修正，总值低于9即刻触发心魔幻境干扰。",
            "投掷2d6叠加心境修正",
        ),
        (
            "余波与惩罚",
            "余波与惩罚：渡劫结束后必须在「四个时辰」内归还灯盏，逾期未还者永久封禁丹田三成灵力。",
            "永久封禁丹田三成灵力",
        ),
    ];

    let mut raw_blocks = Vec::with_capacity(sections.len());
    for (heading, exact_clause, _) in &sections {
        let block = format!(
            "## {heading}\n{}\n{exact_clause}",
            format!("【{heading}详述】玄渊界古老典籍中关于{heading}的繁复仪式仪轨与环境气机流转记录。").repeat(3)
        );
        raw_blocks.push(block);
    }
    let full_rule = raw_blocks.join("\n\n");
    let rule_entry = make_entry(
        "玄渊界玩法书",
        200,
        "玩法机制：五段借灯渡劫",
        &["借灯渡劫"],
        &full_rule,
        false,
    );
    wi_repo
        .put_book("玄渊界玩法书", 1, vec![rule_entry.clone()])
        .await;

    let mut units = Vec::with_capacity(sections.len());
    let mut cursor = 0usize;
    for (idx, ((heading, _, _), block)) in sections.iter().zip(raw_blocks.iter()).enumerate() {
        let rel = full_rule[cursor..].find(block.as_str()).unwrap();
        let byte_start = cursor + rel;
        let byte_end = byte_start + block.len();
        cursor = byte_end;

        units.push(CompiledUnit {
            unit_id: format!("玄渊界玩法书#200#u{idx:02}:mechanics"),
            book_name: "玄渊界玩法书".to_string(),
            uid: 200,
            content_sha256: rule_entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: String::new(),
            title: format!("五段借灯渡劫 · 渡劫仪轨 (part {})", idx + 1),
            compact_text: format!("{heading}简略摘要。"),
            activation_condition: format!("执行{heading}阶段时启用"),
            termination_condition: String::new(),
            trigger_intents: vec!["突破境界".to_string(), (*heading).to_string()],
            byte_start,
            byte_end,
            token_count: estimate_tokens_fast(&full_rule[byte_start..byte_end]),
        });
    }

    let bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "玄渊界玩法书".to_string(),
            uid: 200,
            content_sha256: rule_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "五段借灯渡劫完整玩法规则。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units,
        triples: Vec::new(),
    };
    compiler_repo
        .upsert_compiled_entry_bundle(bundle)
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Reconstructor selects only u00 and requests no verbatim spans; atomic closure + auto-verbatim
    // must pull and fetch all 5 units (u00..=u04) without truncating the 5th aftermath/penalty unit.
    let select_only_first_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": ["玄渊界玩法书#200#u00:mechanics"],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 260,
            completion_tokens: 60,
        })
    });

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "玄渊界玩法书".to_string())],
        user_input: "子夜时分我步入祭坛，打算立刻冲关突破境界。".to_string(),
        token_budget: 3600,
        use_llm_reconstructor: true,
        enable_atomic_closure: true,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&select_only_first_llm))
        .await
        .expect("five-unit gameplay mechanics plan succeeds");

    let expected_ids: Vec<String> = (0..5)
        .map(|idx| format!("玄渊界玩法书#200#u{idx:02}:mechanics"))
        .collect();
    assert_eq!(
        result.trace.verbatim_spans_fetched, expected_ids,
        "all 5 gameplay mechanics units must be pulled by atomic closure and fetched verbatim in order"
    );
    for expected_id in &expected_ids {
        assert!(
            result.brief.included_unit_ids.contains(expected_id),
            "brief must include {expected_id}: {:?}",
            result.brief.included_unit_ids
        );
    }
    for (_, _, marker) in &sections {
        assert!(
            result.brief.text.contains(marker),
            "brief must preserve exact verbatim marker `{marker}`: {}",
            result.brief.text
        );
    }
}

// ============================================================================
// Codex Review Regression Tests (P1-01 .. P1-06, P2-03, P2-04)
// ============================================================================

#[tokio::test]
async fn p1_01_metadata_changes_invalidate_incremental_cache_without_content_change() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let mut entry_a = make_entry(
        "元测试书",
        1,
        "阿米娅",
        &["阿米娅"],
        "阿米娅是罗德岛公开领袖，源石技艺出众。",
        false,
    );
    let mut entry_b = make_entry(
        "元测试书",
        2,
        "凯尔希",
        &["凯尔希"],
        "凯尔希是罗德岛医疗部负责人，常伴Mon3tr。",
        false,
    );
    let mut entry_c = make_entry(
        "元测试书",
        3,
        "博士",
        &["博士"],
        "博士负责战术指挥与行动调度。",
        false,
    );
    wi_repo
        .put_book(
            "元测试书",
            1,
            vec![entry_a.clone(), entry_b.clone(), entry_c.clone()],
        )
        .await;

    let first = service
        .compile_books(&["元测试书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(first.entries_compiled_local, 3);
    assert_eq!(
        compiler_repo
            .list_compiled_units(&["元测试书".to_string()])
            .await
            .unwrap()
            .len(),
        3
    );

    // Mutate metadata WITHOUT changing content or SHA:
    // - entry_a: disabled = true -> becomes SystemOnly with 0 units
    // - entry_b: comment changed to `[mvu_update]` -> becomes BackgroundUpdaterOnly with 0 units
    // - entry_c: inclusion_group changed -> unit exclusive_group must update
    entry_a.disabled = true;
    entry_b.comment = "[mvu_update] 凯尔希状态同步".to_string();
    entry_c.inclusion_group = "custom_group:doctor".to_string();
    wi_repo
        .put_book(
            "元测试书",
            2,
            vec![entry_a.clone(), entry_b.clone(), entry_c.clone()],
        )
        .await;

    let second = service
        .compile_books(&["元测试书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(
        second.entries_skipped_cached, 0,
        "metadata mutations must invalidate incremental cache even with identical content SHA"
    );
    assert_eq!(second.entries_filtered_non_foreground, 2);
    assert_eq!(second.entries_compiled_local, 1);

    let stored_entries = compiler_repo
        .list_compiled_entries(&["元测试书".to_string()])
        .await
        .unwrap();
    assert_eq!(
        stored_entries.iter().find(|e| e.uid == 1).unwrap().audience,
        EntryAudience::SystemOnly
    );
    assert_eq!(
        stored_entries.iter().find(|e| e.uid == 2).unwrap().audience,
        EntryAudience::BackgroundUpdaterOnly
    );

    let stored_units = compiler_repo
        .list_compiled_units(&["元测试书".to_string()])
        .await
        .unwrap();
    assert_eq!(stored_units.len(), 1);
    assert_eq!(stored_units[0].uid, 3);
    assert_eq!(stored_units[0].exclusive_group, "custom_group:doctor");

    // Re-running with unchanged metadata hits cache cleanly for all 3 entries.
    let third = service
        .compile_books(&["元测试书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(third.entries_skipped_cached, 3);
}

#[tokio::test]
async fn p1_02_planner_auto_refreshes_on_mutation_addition_deletion_and_rejects_live_verbatim_hash_mismatch() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let old_char = make_entry(
        "动态世界",
        1,
        "陈晖洁",
        &["陈晖洁"],
        "陈晖洁手持赤霄剑，曾任龙门近卫局高级督察。",
        false,
    );
    let doomed_char = make_entry(
        "动态世界",
        2,
        "星熊",
        &["星熊"],
        "星熊手持般若盾牌，是龙门近卫局重装督察。",
        false,
    );
    wi_repo
        .put_book("动态世界", 1, vec![old_char, doomed_char])
        .await;

    service
        .compile_books(&["动态世界".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();

    // Mutate uid 1, delete uid 2, and add uid 3 without manually invoking `compile_books`.
    let updated_char = make_entry(
        "动态世界",
        1,
        "陈晖洁",
        &["陈晖洁"],
        "陈晖洁如今离开近卫局，携带假日高压水枪游历泰拉。",
        false,
    );
    let added_char = make_entry(
        "动态世界",
        3,
        "林雨霞",
        &["林雨霞"],
        "林雨霞掌管龙门贫民区灰影情报网，擅长琉璃屏障法术。",
        false,
    );
    wi_repo
        .put_book("动态世界", 2, vec![updated_char, added_char])
        .await;

    let plan_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "动态世界".to_string())],
                user_input: "陈晖洁、星熊和林雨霞最近都在忙什么？".to_string(),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("auto-refreshed plan succeeds");

    assert!(
        plan_res.brief.text.contains("假日高压水枪"),
        "mutated entry content must be auto-refreshed: {}",
        plan_res.brief.text
    );
    assert!(
        !plan_res.brief.text.contains("赤霄剑"),
        "stale pre-mutation content must not leak: {}",
        plan_res.brief.text
    );
    assert!(
        plan_res.brief.text.contains("琉璃屏障法术"),
        "newly added entry must be auto-compiled and recalled: {}",
        plan_res.brief.text
    );
    assert!(
        !plan_res.brief.text.contains("般若盾牌"),
        "deleted entry must be pruned and never recalled: {}",
        plan_res.brief.text
    );

    // Defense-in-depth Step 3 verbatim hash guard: simulate a concurrent source mutation
    // occurring right between Step 1 (`list_entries_for_books`) and Step 3 (`get_entry`).
    let outfit_padding = "深海蓝丝绒礼服，裙摆暗纹缀有星辰流苏与细密银线刺绣，在甲板夜风下泛起微光。".repeat(5);
    let detail_content = format!(
        "<基础档案>\n{}\n</基础档案>\n\n<礼服与配饰>\n{}\n内侧编号：VERBATIM-SAFE-7788。\n</礼服与配饰>",
        "海伦娜是白鹰轻巡洋舰，配备先进的SG对海搜索雷达，性格温和细腻。".repeat(10),
        outfit_padding,
    );
    let helena = make_entry("校验书", 10, "海伦娜", &["海伦娜"], &detail_content, false);
    wi_repo.put_book("校验书", 1, vec![helena.clone()]).await;
    service
        .compile_books(&["校验书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();

    // Mutated version returned ONLY by `get_entry` (concurrent edit race!).
    let mutated_helena = make_entry(
        "校验书",
        10,
        "海伦娜",
        &["海伦娜"],
        &"TAMPERED_LIVE_CONTENT_SHOULD_NEVER_BE_SLICED_INTO_BRIEF ".repeat(40),
        false,
    );
    wi_repo
        .set_get_entry_override("校验书", 10, mutated_helena)
        .await;

    let mismatch_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "校验书".to_string())],
                user_input: "海伦娜那件礼服内侧的编号具体是什么？".to_string(),
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("plan succeeds safely while rejecting mismatched verbatim span");

    assert!(
        mismatch_res.trace.verbatim_spans_fetched.is_empty(),
        "hash-mismatched live entry must NOT be accepted as verbatim span: {:?}",
        mismatch_res.trace.verbatim_spans_fetched
    );
    assert!(
        mismatch_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("verbatim_hash_mismatch_rejected")),
        "verbatim hash mismatch must emit diagnostic: {:?}",
        mismatch_res.trace.diagnostics
    );
    assert!(
        !mismatch_res
            .brief
            .text
            .contains("TAMPERED_LIVE_CONTENT_SHOULD_NEVER_BE_SLICED_INTO_BRIEF"),
        "tampered bytes must never leak into <scene_brief>: {}",
        mismatch_res.brief.text
    );
}

#[tokio::test]
async fn p1_03_offline_compiler_publishes_atomically_and_propagates_revision_conflict() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let long_body = "白金是卡西米尔无胄盟出身的狙击干员，手持复合反曲弓，擅长远程压制与隐蔽狙杀。".repeat(12);
    let entry = make_entry("冲突书", 1, "白金", &["白金"], &long_body, false);
    wi_repo.put_book("冲突书", 1, vec![entry]).await;
    compiler_repo.set_live_book_revision("冲突书", Some(1)).await;

    // 1. Initial local compile publishes once atomically.
    let initial = service
        .compile_books(&["冲突书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .expect("initial local compile succeeds");
    assert_eq!(initial.entries_compiled_local, 1);
    assert_eq!(compiler_repo.publish_call_count(), 1);

    // 2. Unchanged incremental compile is a fast cached no-op (does NOT republish).
    let noop = service
        .compile_books(&["冲突书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .expect("cached no-op succeeds");
    assert_eq!(noop.entries_skipped_cached, 1);
    assert_eq!(
        compiler_repo.publish_call_count(),
        1,
        "cached no-op must skip publish_compiled_book_snapshot"
    );

    // 3. Simulate a concurrent book edit bumping live revision 1 -> 2 DURING LLM enrichment!
    let repo_for_llm = Arc::clone(&compiler_repo);
    let racy_llm = MockCompilerLlm::new(move |req| {
        let parsed: Value = serde_json::from_str(&req.user_prompt).unwrap();
        let first_uid = parsed["units"][0]["unit_id"].as_str().unwrap();
        // Bump book revision concurrently before `publish_compiled_book_snapshot` runs.
        repo_for_llm
            .live_book_revisions
            .try_lock()
            .unwrap()
            .insert("冲突书".to_string(), Some(2));

        Ok(CompilerLlmResponse {
            text: json!({
                "core_card": "白金（应该因版本冲突回滚）",
                "disambiguation_hints": ["卡西米尔"],
                "units": [{
                    "unit_id": first_uid,
                    "title": "白金 · 冲突快照",
                    "compact_text": "不应落盘的冲突摘要"
                }],
                "triples": []
            })
            .to_string(),
            prompt_tokens: 150,
            completion_tokens: 50,
        })
    });

    let err = service
        .compile_books(
            &["冲突书".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 1,
            },
            Some(&racy_llm),
        )
        .await
        .expect_err("mid-compile revision drift must fail with Conflict");

    assert!(
        matches!(err, ApplicationError::Conflict(_)),
        "expected ApplicationError::Conflict, got {err:?}"
    );

    // Previous committed local snapshot must remain completely intact (atomic rollback!).
    let stored = compiler_repo
        .list_compiled_entries(&["冲突书".to_string()])
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].compiler_mode, CompilerSourceMode::LocalHeuristic);
    assert!(!stored[0].core_card.contains("应该因版本冲突回滚"));
}

#[tokio::test]
async fn p1_04_unified_admission_gate_blocks_llm_reconstructor_quarantine_sensory_and_verbatim_bypasses() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let amiya = make_entry(
        "门禁书",
        1,
        "阿米娅",
        &["阿米娅"],
        "阿米娅是罗德岛公开领袖，源石技艺出众，性格坚定温柔。",
        false,
    );
    let schwarz = make_entry(
        "门禁书",
        2,
        "黑",
        &["黑"],
        "黑是汐斯塔城主府保镖，擅长使用重型弩箭保护锡兰小姐。",
        false,
    );
    let sensory = make_entry(
        "门禁书",
        3,
        "五感描写引擎：足部微距触觉",
        &["鞋子", "冷雨"],
        "【五感描写引擎】放大赤足触觉、丝袜光影与微距呼吸细节。",
        false,
    );
    let prose_a = make_entry(
        "门禁书",
        4,
        "文风规范：冷峻镜头",
        &["文风"],
        "【文风规则A】保持冷峻克制的电影长镜头叙事，用动作留白传达张力。",
        true,
    );
    let prose_b = make_entry(
        "门禁书",
        5,
        "文风规范：抒情散文",
        &["笔法"],
        "【文风规则B】以绵长华丽的散文句式铺陈内心独白与繁复比喻修辞。",
        true,
    );
    wi_repo
        .put_book(
            "门禁书",
            1,
            vec![amiya, schwarz, sensory, prose_a, prose_b],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    service
        .compile_books(&["门禁书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();

    let units = compiler_repo
        .list_compiled_units(&["门禁书".to_string()])
        .await
        .unwrap();
    let amiya_uid = units.iter().find(|u| u.uid == 1).unwrap().unit_id.clone();
    let schwarz_uid = units.iter().find(|u| u.uid == 2).unwrap().unit_id.clone();
    let sensory_uid = units.iter().find(|u| u.uid == 3).unwrap().unit_id.clone();
    let prose_a_uid = units.iter().find(|u| u.uid == 4).unwrap().unit_id.clone();
    let prose_b_uid = units.iter().find(|u| u.uid == 5).unwrap().unit_id.clone();

    let amiya_c = amiya_uid.clone();
    let schwarz_c = schwarz_uid.clone();
    let sensory_c = sensory_uid.clone();
    let prose_a_c = prose_a_uid.clone();
    let prose_b_c = prose_b_uid.clone();

    // Malicious LLM Reconstructor attempts ALL 3 bypass vectors simultaneously!
    let adversarial_llm = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [sensory_c],
                "selected_characters": [amiya_c, schwarz_c],
                "selected_skills": [sensory_c, prose_a_c, prose_b_c],
                "selected_references": [],
                "need_verbatim_spans": [schwarz_c, sensory_c, prose_b_c],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 220,
            completion_tokens: 70,
        })
    });

    // Ordinary non-sensual turn mentioning `黑夜`, `鞋子`, `冷雨`, and `阿米娅`.
    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "门禁书".to_string())],
        user_input: "黑夜下着冷雨，我穿好鞋子去找阿米娅汇报今日巡逻情况。".to_string(),
        use_llm_reconstructor: true,
        enable_atomic_closure: true,
        ..Default::default()
    };

    let result = service
        .plan_world_context(&req, Some(&adversarial_llm))
        .await
        .expect("plan enforces admission invariants cleanly");

    assert!(result.brief.included_unit_ids.contains(&amiya_uid));
    assert!(result.brief.included_unit_ids.contains(&prose_a_uid));
    assert!(
        !result.brief.included_unit_ids.contains(&schwarz_uid),
        "uncorroborated AmbiguousKey `黑` must be blocked even when LLM selects it: {:?}",
        result.brief.included_unit_ids
    );
    assert!(
        !result.brief.included_unit_ids.contains(&sensory_uid),
        "mundane sensory_craft must be blocked across ALL slots even when LLM selects it: {:?}",
        result.brief.included_unit_ids
    );
    assert!(
        !result.brief.included_unit_ids.contains(&prose_b_uid),
        "exclusivity-losing skill must be blocked: {:?}",
        result.brief.included_unit_ids
    );
    assert!(
        result.trace.verbatim_spans_fetched.is_empty(),
        "rejected/dropped units must NEVER be resurrected via need_verbatim_spans: {:?}",
        result.trace.verbatim_spans_fetched
    );
    assert!(!result.brief.text.contains("汐斯塔"));
    assert!(!result.brief.text.contains("丝袜光影"));
    assert!(!result.brief.text.contains("绵长华丽"));
    assert!(
        result
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("ambiguous_key_quarantine_enforced"))
    );
    assert!(
        result
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("sensory_craft_gate_enforced"))
    );
    assert!(
        result
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("verbatim_span_unadmitted_rejected"))
    );
}

#[tokio::test]
async fn p1_05_near_duplicate_skills_preserve_full_persisted_ir_and_dedup_at_runtime() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let shared_rule = "【文风规范】保持叙事克制冷静，严禁机械排比与空洞抒情，优先描写人物肢体细节与环境声响反差。";
    let skill_a = make_entry("去重书", 10, "反八股文风 A", &["文风"], shared_rule, true);
    let skill_b = make_entry(
        "去重书",
        11,
        "反八股文风 B",
        &["笔法"],
        &format!("{shared_rule}保持节奏简洁。"),
        true,
    );
    wi_repo
        .put_book("去重书", 1, vec![skill_a, skill_b.clone()])
        .await;

    let report = service
        .compile_books(&["去重书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(report.entries_compiled_local, 2);

    // 1. Persisted IR must retain FULL units for BOTH skill A and skill B!
    let persisted_units = compiler_repo
        .list_compiled_units(&["去重书".to_string()])
        .await
        .unwrap();
    assert!(persisted_units.iter().any(|u| u.uid == 10));
    assert!(persisted_units.iter().any(|u| u.uid == 11));

    // 2. Online planning dynamically deduplicates A and B to 1 unit in memory.
    let runtime_both = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "去重书".to_string())],
                user_input: "按照文风与笔法继续推进场景描写。".to_string(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        runtime_both.brief.included_unit_ids.len(),
        1,
        "runtime planning must deduplicate near-duplicate skills: {:?}",
        runtime_both.brief.included_unit_ids
    );

    // 3. Delete skill A and re-compile incrementally: skill B stays cached AND is still recalled!
    wi_repo.put_book("去重书", 2, vec![skill_b]).await;
    let inc_report = service
        .compile_books(&["去重书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(inc_report.entries_skipped_cached, 1);

    let after_delete = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "去重书".to_string())],
                user_input: "请严格遵循笔法规则描写雨夜对峙。".to_string(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(after_delete.brief.included_unit_ids.len(), 1);
    assert!(
        after_delete.brief.included_unit_ids[0].starts_with("去重书#11#"),
        "skill B must remain fully recallable after deleting A: {:?}",
        after_delete.brief.included_unit_ids
    );
    assert!(after_delete.brief.text.contains("严禁机械排比"));
}

#[tokio::test]
async fn p1_06_seven_unit_gameplay_mechanics_retains_selected_tail_and_enforces_atomic_group_budget() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let sections = [
        ("第一阶段", "第一阶段条款：踏入禁地前须以霜盐画圆，标记「PHASE-01-SALT」。", "PHASE-01-SALT"),
        ("第二阶段", "第二阶段条款：熄灭随身油灯改持骨灯，标记「PHASE-02-LAMP」。", "PHASE-02-LAMP"),
        ("第三阶段", "第三阶段条款：向北叩首三声默念密语，标记「PHASE-03-OATH」。", "PHASE-03-OATH"),
        ("第四阶段", "第四阶段条款：投掷2d6判定心境稳定度，标记「PHASE-04-DICE」。", "PHASE-04-DICE"),
        ("第五阶段", "第五阶段条款：遭遇幻影时不得回头应答，标记「PHASE-05-ECHO」。", "PHASE-05-ECHO"),
        ("第六阶段", "第六阶段条款：破境瞬间须封存三缕魂火，标记「PHASE-06-SOUL」。", "PHASE-06-SOUL"),
        ("第七终局惩罚", "第七终局惩罚条款：逾期归还灯油将触发终局铁律「PHASE-07-FINAL-PENALTY」。", "PHASE-07-FINAL-PENALTY"),
    ];

    let mut raw_blocks = Vec::with_capacity(sections.len());
    for (heading, clause, _) in &sections {
        raw_blocks.push(format!(
            "## {heading}\n{}\n{clause}",
            format!("【{heading}细则】古老典籍对{heading}流程与气机变化的详尽规范说明。").repeat(3)
        ));
    }
    let full_rule = raw_blocks.join("\n\n");
    let rule_entry = make_entry(
        "七段秘境书",
        300,
        "玩法机制：七段禁地仪式",
        &["禁地仪式"],
        &full_rule,
        false,
    );
    let char_entry = make_entry(
        "七段秘境书",
        301,
        "阿米娅",
        &["阿米娅"],
        "人物档案：阿米娅是罗德岛公开领袖，外貌为棕发兔耳，性格温和坚定地陪伴在旁。",
        false,
    );
    wi_repo
        .put_book("七段秘境书", 1, vec![rule_entry.clone(), char_entry.clone()])
        .await;

    let mut mech_units = Vec::with_capacity(sections.len());
    let mut cursor = 0usize;
    for (idx, ((heading, _, _), block)) in sections.iter().zip(raw_blocks.iter()).enumerate() {
        let rel = full_rule[cursor..].find(block.as_str()).unwrap();
        let byte_start = cursor + rel;
        let byte_end = byte_start + block.len();
        cursor = byte_end;
        mech_units.push(CompiledUnit {
            unit_id: format!("七段秘境书#300#u{idx:02}:mechanics"),
            book_name: "七段秘境书".to_string(),
            uid: 300,
            content_sha256: rule_entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: String::new(),
            title: format!("七段禁地仪式 · {heading}"),
            compact_text: format!("{heading}简略摘要。"),
            activation_condition: format!("执行{heading}时启用"),
            termination_condition: String::new(),
            trigger_intents: vec!["禁地仪式".to_string(), (*heading).to_string()],
            byte_start,
            byte_end,
            token_count: estimate_tokens_fast(&full_rule[byte_start..byte_end]),
        });
    }

    let rule_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "七段秘境书".to_string(),
            uid: 300,
            content_sha256: rule_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "七段禁地仪式完整玩法规则。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: mech_units,
        triples: Vec::new(),
    };
    let char_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "七段秘境书".to_string(),
            uid: 301,
            content_sha256: char_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: char_entry.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "七段秘境书#301#u00:core".to_string(),
            book_name: "七段秘境书".to_string(),
            uid: 301,
            content_sha256: char_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "阿米娅 · 核心".to_string(),
            compact_text: char_entry.content.clone(),
            activation_condition: "阿米娅在场时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["阿米娅".to_string()],
            byte_start: 0,
            byte_end: char_entry.content.len(),
            token_count: char_entry.token_count,
        }],
        triples: Vec::new(),
    };
    compiler_repo
        .upsert_compiled_book_bundles(vec![rule_bundle, char_bundle], None)
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Planner explicitly selects unit #7 (`u06:mechanics`, the 7th unit!).
    let select_seventh_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": ["七段秘境书#301#u00:core"],
                "selected_skills": ["七段秘境书#300#u06:mechanics"],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 260,
            completion_tokens: 60,
        })
    });

    // 1. Generous budget: hierarchical scoped closure on a 7-chapter rulebook MUST always retain
    //    core invariants `u00`, explicitly selected chapter `u06`, plus at most 1 strongly matched
    //    sibling (without dragging all unrelated middle chapters into an indivisible blob).
    let generous_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "七段秘境书".to_string())],
                user_input: "阿米娅陪我查看禁地仪式的第七终局惩罚。".to_string(),
                token_budget: 4500,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_seventh_llm),
        )
        .await
        .expect("generous plan succeeds");

    let expected_window = vec![
        "七段秘境书#300#u00:mechanics".to_string(),
        "七段秘境书#300#u01:mechanics".to_string(),
        "七段秘境书#300#u06:mechanics".to_string(),
    ];
    assert_eq!(
        generous_res.trace.verbatim_spans_fetched, expected_window,
        "large chaptered rulebook must retain core u00, selected tail u06, and at most 1 strongly matched sibling in ascending order"
    );
    assert!(generous_res.brief.text.contains("PHASE-01-SALT"));
    assert!(generous_res.brief.text.contains("PHASE-07-FINAL-PENALTY"));
    for id in &expected_window {
        assert!(generous_res.brief.included_unit_ids.contains(id));
    }
    assert!(
        generous_res
            .brief
            .included_unit_ids
            .contains(&"七段秘境书#301#u00:core".to_string())
    );

    // 2. Tight budget: verbatim spans exceed 350 tokens, so hierarchical per-module atomic groups
    //    smoothly degrade via LoD-1 compact fallback instead of dropping the whole rulebook!
    let tight_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "七段秘境书".to_string())],
                user_input: "阿米娅陪我查看禁地仪式的第七终局惩罚。".to_string(),
                token_budget: 350,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_seventh_llm),
        )
        .await
        .expect("tight budget plan succeeds");

    assert!(
        tight_res.brief.estimated_tokens <= 350,
        "tight budget must stay <= 350 tokens, got {}",
        tight_res.brief.estimated_tokens
    );
    assert!(
        tight_res.trace.degraded_to_compact_count > 0,
        "under tight 350-token budget, verbatim rule chapters should degrade smoothly to LoD-1 compact: {:?}",
        tight_res.brief
    );
    assert!(
        tight_res
            .brief
            .included_unit_ids
            .contains(&"七段秘境书#300#u00:mechanics".to_string())
            && tight_res
                .brief
                .included_unit_ids
                .contains(&"七段秘境书#300#u06:mechanics".to_string()),
        "core u00 and explicitly selected u06 must survive via LoD-1 degradation: {:?}",
        tight_res.brief.included_unit_ids
    );
    assert!(
        tight_res
            .brief
            .included_unit_ids
            .contains(&"七段秘境书#301#u00:core".to_string()),
        "character card must still be delivered cleanly under tight budget"
    );
}

#[tokio::test]
async fn p2_03_multi_batch_llm_isolates_patches_and_keeps_local_mode_on_partial_failure() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let mut sections = Vec::new();
    for idx in 1..=10 {
        let body = format!(
            "银灰档案第{idx}段：喀兰贸易董事长兼谢拉格银灰家族家主，精通雪境战术与真银斩编号SA-{idx:02}。"
        )
        .repeat(5);
        sections.push(format!("<银灰章节{idx:02}>\n{body}\n</银灰章节{idx:02}>"));
    }
    let entry = make_entry(
        "分批书",
        40,
        "银灰",
        &["银灰", "SilverAsh"],
        &sections.join("\n\n"),
        false,
    );
    wi_repo.put_book("分批书", 1, vec![entry]).await;

    // Seed local spans first so we know batch 1's unit IDs cleanly.
    service
        .compile_books(&["分批书".to_string()], &CompileBooksOptions::default(), None)
        .await
        .unwrap();
    let local_units = compiler_repo
        .list_compiled_units(&["分批书".to_string()])
        .await
        .unwrap();
    assert_eq!(local_units.len(), 10);
    let batch1_first_uid = local_units[6].unit_id.clone();
    let batch1_orig_title = local_units[6].title.clone();
    let batch0_first_uid = local_units[0].unit_id.clone();

    let batch1_target = batch1_first_uid.clone();
    let partial_fail_llm = MockCompilerLlm::new(move |req| {
        let parsed: Value = serde_json::from_str(&req.user_prompt).unwrap();
        let batch_index = parsed["batch_index"].as_u64().unwrap() as usize;
        let units = parsed["units"].as_array().unwrap();

        if batch_index == 0 {
            let mut patches: Vec<Value> = units
                .iter()
                .map(|u| {
                    json!({
                        "unit_id": u["unit_id"],
                        "title": "银灰 · Batch0 正常补丁",
                        "compact_text": "喀兰贸易董事长银灰的核心战术记录。"
                    })
                })
                .collect();
            // Maliciously attempt to cross-patch a unit belonging to batch 1!
            patches.push(json!({
                "unit_id": batch1_target,
                "title": "ILLEGAL_CROSS_BATCH_MUTATION",
                "compact_text": "NEVER_ALLOWED_TO_OVERWRITE_BATCH1"
            }));

            Ok(CompilerLlmResponse {
                text: json!({
                    "core_card": "银灰：喀兰贸易董事长。",
                    "disambiguation_hints": ["喀兰贸易", "谢拉格"],
                    "units": patches,
                    "triples": [{
                        "subject": "银灰",
                        "predicate": "掌控",
                        "object": "喀兰贸易",
                        "view_kind": "world",
                        "unit_id": batch1_target
                    }]
                })
                .to_string(),
                prompt_tokens: 300,
                completion_tokens: 120,
            })
        } else {
            Err(ApplicationError::Transient(
                "Gateway 503 failed with Authorization: Bearer sk-leak999888 at https://admin:pw@relay.local/v1"
                    .to_string(),
            ))
        }
    });

    let partial_report = service
        .compile_books(
            &["分批书".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 1,
            },
            Some(&partial_fail_llm),
        )
        .await
        .expect("partial batch failure must fall back cleanly");

    assert_eq!(partial_report.entries_compiled_llm, 0);
    assert_eq!(partial_report.entries_compiled_local, 1);
    assert!(
        partial_report
            .diagnostics
            .iter()
            .any(|d| d.contains("partial_llm_compile") && d.contains("1/2")),
        "partial failure must emit partial_llm_compile diagnostic: {:?}",
        partial_report.diagnostics
    );
    // Diagnostics must NEVER leak raw secrets!
    for diag in &partial_report.diagnostics {
        assert!(!diag.contains("sk-leak999888"), "leaked api key in diagnostic: {diag}");
        assert!(!diag.contains("admin:pw"), "leaked basic auth in diagnostic: {diag}");
    }

    let rec = compiler_repo
        .list_compiled_entries(&["分批书".to_string()])
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.uid == 40)
        .unwrap();
    assert_eq!(
        rec.compiler_mode,
        CompilerSourceMode::LocalHeuristic,
        "partial batch failure must keep LocalHeuristic so next incremental run retries"
    );

    let after_partial_units = compiler_repo
        .list_compiled_units(&["分批书".to_string()])
        .await
        .unwrap();
    let unit6 = after_partial_units
        .iter()
        .find(|u| u.unit_id == batch1_first_uid)
        .unwrap();
    assert_eq!(
        unit6.title, batch1_orig_title,
        "batch 0 must NOT overwrite batch 1's unit"
    );
    assert!(!unit6.compact_text.contains("NEVER_ALLOWED_TO_OVERWRITE_BATCH1"));

    // Cross-batch triple targeting batch 1's unit_id must be rebound to batch 0's default unit_id.
    let triples = compiler_repo
        .list_compiled_triples(&["分批书".to_string()])
        .await
        .unwrap();
    let trade_triple = triples
        .iter()
        .find(|t| t.subject == "银灰" && t.object == "喀兰贸易")
        .expect("batch 0 triple persisted");
    assert_eq!(trade_triple.unit_id, batch0_first_uid);

    // Next incremental compile with healthy LLM automatically retries and marks LlmCompiled!
    let healthy_llm = MockCompilerLlm::new(|req| {
        let parsed: Value = serde_json::from_str(&req.user_prompt).unwrap();
        let units = parsed["units"].as_array().unwrap();
        let patches: Vec<Value> = units
            .iter()
            .map(|u| {
                json!({
                    "unit_id": u["unit_id"],
                    "title": "银灰 · 完整编译",
                    "compact_text": "银灰完整语义摘要。"
                })
            })
            .collect();
        Ok(CompilerLlmResponse {
            text: json!({
                "core_card": "银灰：喀兰贸易董事长。",
                "disambiguation_hints": ["喀兰贸易"],
                "units": patches,
                "triples": []
            })
            .to_string(),
            prompt_tokens: 200,
            completion_tokens: 90,
        })
    });

    let retry_report = service
        .compile_books(
            &["分批书".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 2,
            },
            Some(&healthy_llm),
        )
        .await
        .expect("retry compile succeeds");

    assert_eq!(retry_report.entries_compiled_llm, 1);
    assert_eq!(retry_report.entries_skipped_cached, 0);
    assert_eq!(healthy_llm.call_count(), 2);
    let final_rec = compiler_repo
        .list_compiled_entries(&["分批书".to_string()])
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.uid == 40)
        .unwrap();
    assert_eq!(final_rec.compiler_mode, CompilerSourceMode::LlmCompiled);
}

#[test]
fn p2_04_error_and_text_sanitization_redacts_secrets_and_caps_length() {
    let bearer_err = ApplicationError::Unauthorized(
        "Rejected header Bearer sk-abc123456\nwith api_key=secret999 and https://user:pass@proxy.local/v1"
            .to_string(),
    );
    let sanitized = sanitize_error_for_log(&bearer_err);
    assert!(sanitized.starts_with("Unauthorized: "));
    assert!(sanitized.contains("Bearer [REDACTED]"), "{sanitized}");
    assert!(sanitized.contains("api_key=[REDACTED]"), "{sanitized}");
    assert!(
        sanitized.contains("https://[REDACTED]@proxy.local/v1"),
        "{sanitized}"
    );
    assert!(!sanitized.contains("sk-abc123456"));
    assert!(!sanitized.contains("secret999"));
    assert!(!sanitized.contains("user:pass"));
    assert!(!sanitized.contains('\n'));
    assert!(sanitized.chars().count() <= 160);

    let multi_secret = sanitize_text_for_log(
        "HTTP 403 authorization: Bearer eyJsecretToken x-api-key: sk-live_999+abc apikey=topsec token=tok888 secret=sec777 key=AIza999 raw sk-proj-abc123 key-alpha456 http://root:toor@127.0.0.1:8080/v1",
    );
    for leaked in [
        "eyJsecretToken",
        "sk-live_999+abc",
        "topsec",
        "tok888",
        "sec777",
        "AIza999",
        "sk-proj-abc123",
        "key-alpha456",
        "root:toor",
    ] {
        assert!(
            !multi_secret.contains(leaked),
            "secret `{leaked}` must be redacted: {multi_secret}"
        );
    }
    assert!(multi_secret.chars().count() <= 160);

    let prefixed = sanitize_text_for_log("invalid sk-abc123456 and key-xyz987");
    assert_eq!(prefixed, "invalid [REDACTED_KEY] and [REDACTED_KEY]");

    let upstream_err = ApplicationError::UpstreamFailure(UpstreamFailure::network(
        UPSTREAM_NETWORK_CONNECT_FAILED,
        Some("https://bob:s3cr3t@relay.example.com/v1?api_key=mykey123".to_string()),
        "upstream.connect_failed",
    ));
    let safe_upstream = sanitize_error_for_log(&upstream_err);
    assert!(safe_upstream.starts_with("UpstreamFailure: "));
    assert!(!safe_upstream.contains("bob:s3cr3t"));
    assert!(!safe_upstream.contains("mykey123"));
    assert!(safe_upstream.contains("https://[REDACTED]@relay.example.com/v1?api_key=[REDACTED]"));
    assert!(safe_upstream.chars().count() <= 160);

    let long_cjk = format!("中文错误信息：{}", "日志详情片段".repeat(60));
    let clipped = sanitize_text_for_log(&long_cjk);
    assert!(clipped.chars().count() <= 160);
}

// ============================================================================
// Codex Round 2 Regression Tests (P1-01, P1-03, P2-01, P2-02)
// ============================================================================

#[tokio::test]
async fn round2_p1_01_deleted_book_deletes_stale_manifest_and_excludes_from_reconstructor_books_prompt() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let live_entry = make_entry(
        "存活世界书",
        1,
        "阿米娅",
        &["阿米娅"],
        "阿米娅是罗德岛公开领袖，源石技艺出众，性格温和坚定。",
        false,
    );
    let deleted_entry = make_entry(
        "已删旧书",
        2,
        "凯尔希",
        &["凯尔希"],
        "凯尔希是罗德岛医疗部负责人，常伴机械召唤物 Mon3tr。",
        false,
    );
    wi_repo.put_book("存活世界书", 1, vec![live_entry]).await;
    wi_repo.put_book("已删旧书", 1, vec![deleted_entry]).await;
    compiler_repo
        .set_live_book_revision("存活世界书", Some(1))
        .await;
    compiler_repo
        .set_live_book_revision("已删旧书", Some(1))
        .await;

    service
        .compile_books(
            &["存活世界书".to_string(), "已删旧书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("initial compile succeeds");

    assert_eq!(
        compiler_repo
            .list_book_manifests(&["已删旧书".to_string()])
            .await
            .unwrap()
            .len(),
        1
    );

    // Delete `已删旧书` completely from source storage while stale IR + manifest remain.
    wi_repo.delete_world_info("已删旧书").await.unwrap();
    compiler_repo
        .set_live_book_revision("已删旧书", None)
        .await;

    // Also plant an orphan-manifest-only book (0 compiled entries, 1 stale manifest).
    compiler_repo.manifests.lock().await.insert(
        "孤儿清单书".to_string(),
        CompiledBookManifest {
            book_name: "孤儿清单书".to_string(),
            book_revision: 3,
            book_role: "lore".to_string(),
            domain_summary: "已删除但残留孤儿清单的旧书".to_string(),
            skill_slots: Vec::new(),
            entity_count: 0,
            compiled_entry_count: 0,
            updated_at_ms: 1_700_000_000_000,
        },
    );
    compiler_repo
        .set_live_book_revision("孤儿清单书", None)
        .await;

    let captured_prompt: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let captured_clone = Arc::clone(&captured_prompt);

    let mock_reconstructor = MockCompilerLlm::new(move |req| {
        *captured_clone.lock().unwrap() = Some(req.user_prompt.clone());
        let ids = extract_slate_unit_ids(&req.user_prompt);
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": ids,
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 160,
            completion_tokens: 40,
        })
    });

    let result = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![
                    (WorldBookScope::Global, "存活世界书".to_string()),
                    (WorldBookScope::Global, "已删旧书".to_string()),
                    (WorldBookScope::Global, "孤儿清单书".to_string()),
                ],
                user_input: "阿米娅和凯尔希在舰桥商议下一步行动。".to_string(),
                use_llm_reconstructor: true,
                ..Default::default()
            },
            Some(&mock_reconstructor),
        )
        .await
        .expect("plan with deleted books succeeds");

    // Stale entries, units, AND manifests for both deleted books must be atomically purged.
    assert!(
        compiler_repo
            .list_book_manifests(&["已删旧书".to_string()])
            .await
            .unwrap()
            .is_empty(),
        "deleted book's stale manifest must be deleted"
    );
    assert!(
        compiler_repo
            .list_compiled_entries(&["已删旧书".to_string()])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        compiler_repo
            .list_compiled_units(&["已删旧书".to_string()])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        compiler_repo
            .list_book_manifests(&["孤儿清单书".to_string()])
            .await
            .unwrap()
            .is_empty(),
        "orphan-manifest-only deleted book must also be deleted"
    );
    assert_eq!(
        compiler_repo
            .list_book_manifests(&["存活世界书".to_string()])
            .await
            .unwrap()
            .len(),
        1
    );

    // Reconstructor's `BOOKS:` prompt must contain ONLY live book `存活世界书`.
    let prompt = captured_prompt
        .lock()
        .unwrap()
        .clone()
        .expect("reconstructor prompt captured");
    assert!(prompt.contains("BOOKS:\n"), "expected BOOKS section: {prompt}");
    assert!(prompt.contains("存活世界书"), "live book missing: {prompt}");
    assert!(
        !prompt.contains("已删旧书"),
        "deleted book manifest leaked into BOOKS prompt: {prompt}"
    );
    assert!(
        !prompt.contains("孤儿清单书"),
        "orphan deleted book manifest leaked into BOOKS prompt: {prompt}"
    );
    assert!(result.brief.text.contains("阿米娅"));
    assert!(!result.brief.text.contains("Mon3tr"));

    // Subsequent `compile_books` on already-cleaned deleted book is a clean no-op.
    let calls_before = compiler_repo.publish_call_count();
    service
        .compile_books(
            &["已删旧书".to_string(), "孤儿清单书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("repeat compile of absent books is a no-op");
    assert_eq!(
        compiler_repo.publish_call_count(),
        calls_before,
        "absent book with no stale IR/manifest must skip publish_compiled_book_snapshot"
    );
}

#[tokio::test]
async fn round2_p1_03_canonical_slot_routing_reroutes_misplaced_gameplay_mechanics_for_closure_and_verbatim() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let sec0 = format!(
        "## 第一禁律\n{}\n必须先以朱砂封口并宣告「RULE-ALPHA-01」，严禁提前开口。",
        "【灵契仪轨总则】关于灵契开启前净手、摆阵与器物校验的详尽前置约束说明。".repeat(4)
    );
    let sec1 = format!(
        "## 第二判定\n{}\n投掷3d6并消耗「星霜琉璃盏」，触发检定条款「RULE-BETA-02」。",
        "【灵契检定细则】关于不同灵压阶位、器物折损率与外力干扰修正的精确数值描述。".repeat(4)
    );
    let sec2 = format!(
        "## 第三反噬\n{}\n违背誓词者须承受七日寒渊反噬「RULE-GAMMA-03」，期间灵力归零。",
        "【灵契违约惩罚】关于誓约崩裂后的神魂反噬、灵脉封禁时长与救治禁忌的完整原文。".repeat(4)
    );
    let full_rule = format!("{sec0}\n\n{sec1}\n\n{sec2}");

    let rule_entry = make_entry(
        "错槽规则书",
        500,
        "玩法机制：灵契三律",
        &["灵契"],
        &full_rule,
        false,
    );
    let char_entry = make_entry(
        "错槽规则书",
        501,
        "阿米娅",
        &["阿米娅"],
        "人物档案：阿米娅是罗德岛公开领袖，外貌为棕发兔耳，性格温和坚定地同行。",
        false,
    );
    wi_repo
        .put_book("错槽规则书", 1, vec![rule_entry.clone(), char_entry.clone()])
        .await;

    let s0_start = full_rule.find(&sec0).unwrap();
    let s0_end = s0_start + sec0.len();
    let s1_start = full_rule.find(&sec1).unwrap();
    let s1_end = s1_start + sec1.len();
    let s2_start = full_rule.find(&sec2).unwrap();
    let s2_end = s2_start + sec2.len();

    let rule_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "错槽规则书".to_string(),
            uid: 500,
            content_sha256: rule_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "灵契三律玩法规则。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "错槽规则书#500#u00:mechanics".to_string(),
                book_name: "错槽规则书".to_string(),
                uid: 500,
                content_sha256: rule_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: String::new(),
                title: "灵契三律 · 第一禁律".to_string(),
                compact_text: "灵契前置禁律简略摘要。".to_string(),
                activation_condition: "准备启动灵契仪式时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["灵契".to_string(), "缔结灵契".to_string()],
                byte_start: s0_start,
                byte_end: s0_end,
                token_count: estimate_tokens_fast(&full_rule[s0_start..s0_end]),
            },
            CompiledUnit {
                unit_id: "错槽规则书#500#u01:mechanics".to_string(),
                book_name: "错槽规则书".to_string(),
                uid: 500,
                content_sha256: rule_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: String::new(),
                title: "灵契三律 · 第二判定".to_string(),
                compact_text: "灵契判定简略摘要。".to_string(),
                activation_condition: "灵契检定时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["灵契".to_string()],
                byte_start: s1_start,
                byte_end: s1_end,
                token_count: estimate_tokens_fast(&full_rule[s1_start..s1_end]),
            },
            CompiledUnit {
                unit_id: "错槽规则书#500#u02:mechanics".to_string(),
                book_name: "错槽规则书".to_string(),
                uid: 500,
                content_sha256: rule_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: String::new(),
                title: "灵契三律 · 第三反噬".to_string(),
                compact_text: "灵契违约反噬简略摘要。".to_string(),
                activation_condition: "灵契违约时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["灵契".to_string()],
                byte_start: s2_start,
                byte_end: s2_end,
                token_count: estimate_tokens_fast(&full_rule[s2_start..s2_end]),
            },
        ],
        triples: Vec::new(),
    };

    let char_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "错槽规则书".to_string(),
            uid: 501,
            content_sha256: char_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: char_entry.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "错槽规则书#501#u00:core".to_string(),
            book_name: "错槽规则书".to_string(),
            uid: 501,
            content_sha256: char_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "阿米娅 · 核心".to_string(),
            compact_text: char_entry.content.clone(),
            activation_condition: "阿米娅在场时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["阿米娅".to_string()],
            byte_start: 0,
            byte_end: char_entry.content.len(),
            token_count: char_entry.token_count,
        }],
        triples: Vec::new(),
    };

    compiler_repo
        .upsert_compiled_book_bundles(vec![rule_bundle, char_bundle], None)
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Mock LLM misplaces `gameplay_mechanics` unit in `selected_world_facts` AND misplaces
    // character `EntityFacet` in `selected_skills`!
    let misplaced_slot_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": ["错槽规则书#500#u00:mechanics"],
                "selected_characters": [],
                "selected_skills": ["错槽规则书#501#u00:core"],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 220,
            completion_tokens: 55,
        })
    });

    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "错槽规则书".to_string())],
                user_input: "我和阿米娅今夜决定开启灵契仪式。".to_string(),
                token_budget: 4000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&misplaced_slot_llm),
        )
        .await
        .expect("plan with misplaced slots succeeds");

    let expected_mechanics = vec![
        "错槽规则书#500#u00:mechanics".to_string(),
        "错槽规则书#500#u01:mechanics".to_string(),
        "错槽规则书#500#u02:mechanics".to_string(),
    ];
    assert_eq!(
        res.trace.verbatim_spans_fetched, expected_mechanics,
        "misplaced gameplay_mechanics must be rerouted to selected_skills, expanded via closure, and verbatim-fetched"
    );
    for id in &expected_mechanics {
        assert!(res.brief.included_unit_ids.contains(id));
    }
    assert!(
        res.trace
            .diagnostics
            .iter()
            .any(|d| d.contains("canonical_slot_rerouted") && d.contains("错槽规则书#500#u00:mechanics")),
        "rerouting diagnostic expected: {:?}",
        res.trace.diagnostics
    );

    // Complete atomic_group must be delivered inside `<scene_craft_and_rules>`, NOT `<world_facts>`.
    let craft_start = res
        .brief
        .text
        .find("<scene_craft_and_rules>")
        .expect("<scene_craft_and_rules> section present");
    let craft_end = res
        .brief
        .text
        .find("</scene_craft_and_rules>")
        .expect("</scene_craft_and_rules> closing tag present");
    let craft_section = &res.brief.text[craft_start..craft_end];
    assert!(craft_section.contains("RULE-ALPHA-01"), "{craft_section}");
    assert!(craft_section.contains("RULE-BETA-02"), "{craft_section}");
    assert!(craft_section.contains("RULE-GAMMA-03"), "{craft_section}");
    assert!(
        !res.brief.text.contains("<world_facts>"),
        "rerouted mechanics unit must not linger in <world_facts>: {}",
        res.brief.text
    );
    assert!(
        res.brief.text.contains("<present_characters>") && res.brief.text.contains("阿米娅"),
        "misplaced character unit must be canonically routed to <present_characters>: {}",
        res.brief.text
    );

    // Tight budget check: rerouted mechanics group obeys all-or-nothing `atomic_group` delivery.
    let tight_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "错槽规则书".to_string())],
                user_input: "我和阿米娅今夜决定开启灵契仪式。".to_string(),
                token_budget: 260,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&misplaced_slot_llm),
        )
        .await
        .expect("tight budget plan succeeds");
    let mech_count = tight_res
        .brief
        .included_unit_ids
        .iter()
        .filter(|id| id.starts_with("错槽规则书#500#"))
        .count();
    assert!(
        mech_count == 0 || mech_count == 3,
        "rerouted mechanics atomic_group must be all-or-nothing, got {mech_count}/3: {:?}",
        tight_res.brief.included_unit_ids
    );
}

#[tokio::test]
async fn round2_p2_01_explicit_source_inclusion_group_wins_over_llm_without_cache_thrashing() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let long_entity_body = format!(
        "<基础档案>\n{}\n</基础档案>\n\n<战斗配置>\n{}\n</战斗配置>",
        "拉普兰德是叙拉古出身的近卫干员，行事张狂凌厉，对德克萨斯抱有强烈执念。".repeat(8),
        "手持双狼魂长剑，攻击附带源石技艺沉默效果，擅长高频连击切碎敌阵。".repeat(8),
    );
    let mut entity_entry = make_entry(
        "分组优先书",
        1,
        "拉普兰德",
        &["拉普兰德"],
        &long_entity_body,
        false,
    );
    entity_entry.inclusion_group = "custom_group".to_string();
    refresh_entry_derived_fields(&mut entity_entry, false);
    assert!(entity_entry.token_count > 220);

    let long_mech_body = format!(
        "## 玩法规则：血月裁决\n{}\n\n## 违约惩罚\n{}",
        "【玩法机制】每次开启血月裁决须消耗三枚猩红筹码并掷出2d6判定顺逆势。".repeat(8),
        "【惩罚条款】若掷出双一则立即封禁武器技能两回合，且不得使用任何恢复道具。".repeat(8),
    );
    let mut mech_entry = make_entry(
        "分组优先书",
        2,
        "玩法机制：血月裁决",
        &["血月裁决"],
        &long_mech_body,
        false,
    );
    mech_entry.inclusion_group = "custom_mech_group".to_string();
    refresh_entry_derived_fields(&mut mech_entry, false);
    assert!(mech_entry.token_count > 220);

    wi_repo
        .put_book("分组优先书", 1, vec![entity_entry, mech_entry])
        .await;

    let override_attempt_llm = MockCompilerLlm::new(|req| {
        let parsed: Value = serde_json::from_str(&req.user_prompt).unwrap();
        let patches: Vec<Value> = parsed["units"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| {
                json!({
                    "unit_id": u["unit_id"],
                    "exclusive_group": "llm_override",
                    "title": u["title"],
                    "compact_text": "LLM 语义精简摘要。"
                })
            })
            .collect();
        Ok(CompilerLlmResponse {
            text: json!({
                "core_card": "精简核心档案。",
                "disambiguation_hints": ["叙拉古"],
                "units": patches,
                "triples": []
            })
            .to_string(),
            prompt_tokens: 210,
            completion_tokens: 90,
        })
    });

    let first_report = service
        .compile_books(
            &["分组优先书".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 2,
            },
            Some(&override_attempt_llm),
        )
        .await
        .expect("LLM compile succeeds");
    assert_eq!(first_report.entries_compiled_llm, 2);
    let llm_calls_after_first = override_attempt_llm.call_count();
    let publish_calls_after_first = compiler_repo.publish_call_count();
    assert!(llm_calls_after_first >= 2);
    assert_eq!(publish_calls_after_first, 1);

    let persisted_units = compiler_repo
        .list_compiled_units(&["分组优先书".to_string()])
        .await
        .unwrap();
    let entity_units: Vec<&CompiledUnit> = persisted_units.iter().filter(|u| u.uid == 1).collect();
    let mech_units: Vec<&CompiledUnit> = persisted_units.iter().filter(|u| u.uid == 2).collect();
    assert!(!entity_units.is_empty());
    assert!(!mech_units.is_empty());
    for u in entity_units {
        assert_eq!(
            u.exclusive_group, "custom_group",
            "explicit source inclusion_group must win over LLM exclusive_group override"
        );
    }
    for u in mech_units {
        assert_eq!(
            u.exclusive_group, "custom_mech_group",
            "explicit source inclusion_group on mechanics must win over LLM override"
        );
    }

    // Subsequent `compile_books` must hit fresh cache with ZERO recompile or LLM calls.
    let second_report = service
        .compile_books(
            &["分组优先书".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 2,
            },
            Some(&override_attempt_llm),
        )
        .await
        .expect("cached compile succeeds");
    assert_eq!(second_report.entries_skipped_cached, 2);
    assert_eq!(second_report.entries_compiled_llm, 0);
    assert_eq!(second_report.entries_compiled_local, 0);
    assert_eq!(override_attempt_llm.call_count(), llm_calls_after_first);
    assert_eq!(compiler_repo.publish_call_count(), publish_calls_after_first);

    // Subsequent `plan_world_context` must also hit fresh cache (no Step 0 recompile!).
    let plan_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "分组优先书".to_string())],
                user_input: "拉普兰德在酒馆外准备触发血月裁决。".to_string(),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("plan hits fresh cache");
    assert!(!plan_res.brief.included_unit_ids.is_empty());
    assert_eq!(
        compiler_repo.publish_call_count(),
        publish_calls_after_first,
        "plan_world_context must NOT suffer cache thrashing on explicit inclusion_group"
    );
}

#[test]
fn round2_p2_02_sanitize_log_redacts_rfc3986_userinfo_with_semicolon_and_comma() {
    let raw_url = "https://demo:fake;password,extra@example.invalid/v1?api_key=secret123";

    let sanitized_text = sanitize_text_for_log(raw_url);
    assert_eq!(
        sanitized_text,
        "https://[REDACTED]@example.invalid/v1?api_key=[REDACTED]"
    );
    assert!(!sanitized_text.contains("fake;password,extra"));
    assert!(!sanitized_text.contains("password,extra"));
    assert!(!sanitized_text.contains("secret123"));

    let backtick_wrapped = format!("request failed for `{raw_url}` during retry");
    let sanitized_backtick = sanitize_text_for_log(&backtick_wrapped);
    assert_eq!(
        sanitized_backtick,
        "request failed for `https://[REDACTED]@example.invalid/v1?api_key=[REDACTED]` during retry"
    );
    assert!(!sanitized_backtick.contains("fake;password,extra"));
    assert!(!sanitized_backtick.contains("secret123"));

    let angle_with_at_in_pw = "<https://demo:p@ss;word,extra@example.invalid/v1?api_key=secret123>";
    let sanitized_angle = sanitize_text_for_log(angle_with_at_in_pw);
    assert_eq!(
        sanitized_angle,
        "<https://[REDACTED]@example.invalid/v1?api_key=[REDACTED]>"
    );
    assert!(!sanitized_angle.contains("p@ss;word,extra"));
    assert!(!sanitized_angle.contains("secret123"));

    let err = ApplicationError::UpstreamFailure(UpstreamFailure::network(
        UPSTREAM_NETWORK_CONNECT_FAILED,
        Some(raw_url.to_string()),
        "upstream.connect_failed",
    ));
    let sanitized_err = sanitize_error_for_log(&err);
    assert!(sanitized_err.starts_with("UpstreamFailure: "));
    assert!(
        sanitized_err.contains("https://[REDACTED]@example.invalid/v1?api_key=[REDACTED]"),
        "{sanitized_err}"
    );
    assert!(!sanitized_err.contains("fake;password,extra"));
    assert!(!sanitized_err.contains("secret123"));
}

// ============================================================================
// Codex Round 3 Regression Tests (P1-01, P2-01)
// ============================================================================

#[tokio::test]
async fn round3_p1_01_post_closure_exclusivity_prevents_cross_entry_group_conflict_atomically() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let sec_a0 = format!(
        "## 玩法总则\n{}\n开启星陨赌局时必须宣读「MECH-A-U00-MARKER」。",
        "【玩法机制】星陨赌局前置筹码清点、入场仪式与开局站位约束细则说明。".repeat(4)
    );
    let sec_a1 = format!(
        "## 违约反噬\n{}\n中途离席者触发「MECH-A-U01-MARKER」并进入互斥规则组 G。",
        "【玩法机制】星陨赌局违约结算、筹码没收比例与反噬持续回合的完整条款。".repeat(4)
    );
    let full_a = format!("{sec_a0}\n\n{sec_a1}");

    // Entry A: multi-unit `gameplay_mechanics` with NO explicit `inclusion_group`;
    // `u00` has empty `exclusive_group`, while LLM-inferred sibling `u01` has `exclusive_group = "G"`.
    let entry_a = make_entry(
        "闭包互斥书",
        600,
        "玩法机制：星陨赌局",
        &["星陨赌局"],
        &full_a,
        false,
    );

    // Entry B: another skill entry with `exclusive_group = "G"`.
    let mut entry_b = make_entry(
        "闭包互斥书",
        601,
        "文风指令：古风竞局法则",
        &["星陨赌局"],
        "文风与叙事规范：启用古风竞局叙述模式「SKILL-B-G-MARKER」，全程保持克制旁白视角。",
        false,
    );
    entry_b.inclusion_group = "G".to_string();
    refresh_entry_derived_fields(&mut entry_b, false);

    wi_repo
        .put_book("闭包互斥书", 1, vec![entry_a.clone(), entry_b.clone()])
        .await;

    let a0_start = full_a.find(&sec_a0).unwrap();
    let a0_end = a0_start + sec_a0.len();
    let a1_start = full_a.find(&sec_a1).unwrap();
    let a1_end = a1_start + sec_a1.len();

    let bundle_a = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "闭包互斥书".to_string(),
            uid: 600,
            content_sha256: entry_a.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星陨赌局玩法机制。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "闭包互斥书#600#u00:mechanics".to_string(),
                book_name: "闭包互斥书".to_string(),
                uid: 600,
                content_sha256: entry_a.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: String::new(),
                title: "星陨赌局 · 玩法总则".to_string(),
                compact_text: "星陨赌局开局简略摘要。".to_string(),
                activation_condition: "开启星陨赌局时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["星陨赌局".to_string()],
                byte_start: a0_start,
                byte_end: a0_end,
                token_count: estimate_tokens_fast(&full_a[a0_start..a0_end]),
            },
            CompiledUnit {
                unit_id: "闭包互斥书#600#u01:mechanics".to_string(),
                book_name: "闭包互斥书".to_string(),
                uid: 600,
                content_sha256: entry_a.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: "G".to_string(),
                title: "星陨赌局 · 违约反噬".to_string(),
                compact_text: "星陨赌局违约简略摘要。".to_string(),
                activation_condition: "星陨赌局违约时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["星陨赌局".to_string()],
                byte_start: a1_start,
                byte_end: a1_end,
                token_count: estimate_tokens_fast(&full_a[a1_start..a1_end]),
            },
        ],
        triples: Vec::new(),
    };

    let bundle_b = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "闭包互斥书".to_string(),
            uid: 601,
            content_sha256: entry_b.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_b.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "闭包互斥书#601#u00:rule".to_string(),
            book_name: "闭包互斥书".to_string(),
            uid: 601,
            content_sha256: entry_b.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "rule".to_string(),
            domain_slot: "prose_style".to_string(),
            exclusive_group: "G".to_string(),
            title: "古风竞局法则".to_string(),
            compact_text: entry_b.content.clone(),
            activation_condition: "星陨赌局叙事时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["星陨赌局".to_string()],
            byte_start: 0,
            byte_end: entry_b.content.len(),
            token_count: entry_b.token_count,
        }],
        triples: Vec::new(),
    };

    let manifest = CompiledBookManifest {
        book_name: "闭包互斥书".to_string(),
        book_revision: 1,
        book_role: "skill".to_string(),
        domain_summary: "星陨赌局与古风竞局规则集".to_string(),
        skill_slots: vec!["gameplay_mechanics".to_string(), "prose_style".to_string()],
        entity_count: 0,
        compiled_entry_count: 2,
        updated_at_ms: 1_700_000_000_000,
    };

    compiler_repo
        .upsert_compiled_book_bundles(vec![bundle_a, bundle_b], Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Ordering 1: Planner selects [B(G), A#u00("")] -> B(G) wins group G, and the entire
    // `gameplay_mechanics` entry A (BOTH u00 and u01) must be dropped atomically.
    let b_before_a_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [
                    "闭包互斥书#601#u00:rule",
                    "闭包互斥书#600#u00:mechanics"
                ],
                "selected_references": [],
                "need_verbatim_spans": ["闭包互斥书#600#u00:mechanics"],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 50,
        })
    });

    let res_b_wins = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "闭包互斥书".to_string())],
                user_input: "我们现在开启星陨赌局。".to_string(),
                token_budget: 4000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&b_before_a_llm),
        )
        .await
        .expect("plan ordering [B(G), A#u00] succeeds");

    assert_eq!(
        res_b_wins.brief.included_unit_ids,
        vec!["闭包互斥书#601#u00:rule".to_string()],
        "B(G) must win and drop BOTH A#u00 and A#u01 atomically; got {:?}",
        res_b_wins.brief.included_unit_ids
    );
    assert!(
        res_b_wins.brief.text.contains("SKILL-B-G-MARKER"),
        "winning skill B must appear in <scene_brief>: {}",
        res_b_wins.brief.text
    );
    assert!(
        !res_b_wins.brief.text.contains("MECH-A-U00-MARKER")
            && !res_b_wins.brief.text.contains("MECH-A-U01-MARKER")
            && !res_b_wins.brief.text.contains("星陨赌局开局简略摘要"),
        "losing mechanics entry A must be dropped completely with zero partial units: {}",
        res_b_wins.brief.text
    );
    assert!(
        res_b_wins.trace.verbatim_spans_fetched.is_empty(),
        "dropped entry A must not survive into verbatim fetch: {:?}",
        res_b_wins.trace.verbatim_spans_fetched
    );
    assert!(
        res_b_wins.trace.diagnostics.iter().any(|d| d.contains(
            "planner post_closure_atomic_exclusivity_dropped_entry: 闭包互斥书#600 (conflict on group=G)"
        )),
        "expected atomic drop diagnostic, got: {:?}",
        res_b_wins.trace.diagnostics
    );

    // Ordering 2: Planner selects [A#u00(""), B(G)] -> A expands to [A#u00, A#u01(G)],
    // claims group G, and drops B(G) cleanly while delivering full atomic A.
    let a_before_b_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [
                    "闭包互斥书#600#u00:mechanics",
                    "闭包互斥书#601#u00:rule"
                ],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 50,
        })
    });

    let res_a_wins = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "闭包互斥书".to_string())],
                user_input: "我们现在开启星陨赌局。".to_string(),
                token_budget: 4000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&a_before_b_llm),
        )
        .await
        .expect("plan ordering [A#u00, B(G)] succeeds");

    assert_eq!(
        res_a_wins.brief.included_unit_ids,
        vec![
            "闭包互斥书#600#u00:mechanics".to_string(),
            "闭包互斥书#600#u01:mechanics".to_string(),
        ],
        "A must expand atomically, claim group G, and drop B(G); got {:?}",
        res_a_wins.brief.included_unit_ids
    );
    assert!(
        res_a_wins.brief.text.contains("MECH-A-U00-MARKER")
            && res_a_wins.brief.text.contains("MECH-A-U01-MARKER"),
        "full atomic mechanics entry A must appear in <scene_brief>: {}",
        res_a_wins.brief.text
    );
    assert!(
        !res_a_wins.brief.text.contains("SKILL-B-G-MARKER"),
        "conflicting skill B(G) must be dropped when A claims G: {}",
        res_a_wins.brief.text
    );
}

#[test]
fn round3_p2_01_sanitize_log_redacts_all_rfc3986_userinfo_subdelims_and_ipv6() {
    let paren_pw = "https://demo:fake)password@example.invalid/v1";
    let sanitized_paren = sanitize_text_for_log(paren_pw);
    assert_eq!(sanitized_paren, "https://[REDACTED]@example.invalid/v1");
    for leaked in ["demo", "fake", "password", "fake)password"] {
        assert!(
            !sanitized_paren.contains(leaked),
            "leaked '{leaked}' in: {sanitized_paren}"
        );
    }

    let full_subdelims =
        "https://demo:fake'pass(1);2,3!$&*+=@example.invalid/v1?api_key=secret123";
    let sanitized_subdelims = sanitize_text_for_log(full_subdelims);
    assert_eq!(
        sanitized_subdelims,
        "https://[REDACTED]@example.invalid/v1?api_key=[REDACTED]"
    );
    for leaked in ["demo", "fake", "pass", "!$&*+=", "secret123"] {
        assert!(
            !sanitized_subdelims.contains(leaked),
            "leaked '{leaked}' in: {sanitized_subdelims}"
        );
    }

    let single_quoted = "'https://demo:p'w)d@example.invalid'";
    let sanitized_quoted = sanitize_text_for_log(single_quoted);
    assert_eq!(sanitized_quoted, "'https://[REDACTED]@example.invalid'");
    for leaked in ["demo", "p'w)d", "p'w", "w)d"] {
        assert!(
            !sanitized_quoted.contains(leaked),
            "leaked '{leaked}' in: {sanitized_quoted}"
        );
    }

    let ipv6_url =
        "https://demo:fake'pass(1);2,3!$&*+=@[2001:db8::1]:8443/v1?api_key=secret123";
    let sanitized_ipv6 = sanitize_text_for_log(ipv6_url);
    assert_eq!(
        sanitized_ipv6,
        "https://[REDACTED]@[2001:db8::1]:8443/v1?api_key=[REDACTED]"
    );
    for leaked in ["demo", "fake", "pass", "!$&*+=", "secret123"] {
        assert!(
            !sanitized_ipv6.contains(leaked),
            "leaked '{leaked}' in: {sanitized_ipv6}"
        );
    }

    let err = ApplicationError::UpstreamFailure(UpstreamFailure::network(
        UPSTREAM_NETWORK_CONNECT_FAILED,
        Some(full_subdelims.to_string()),
        "upstream.connect_failed",
    ));
    let sanitized_err = sanitize_error_for_log(&err);
    assert!(
        sanitized_err.contains("https://[REDACTED]@example.invalid/v1?api_key=[REDACTED]"),
        "{sanitized_err}"
    );
    for leaked in ["demo", "fake", "pass", "!$&*+=", "secret123"] {
        assert!(
            !sanitized_err.contains(leaked),
            "leaked '{leaked}' in: {sanitized_err}"
        );
    }
}

// ============================================================================
// Codex Round 4 Regression Tests (P1-01)
// ============================================================================

#[tokio::test]
async fn round4_p1_01_post_closure_exclusivity_does_not_drop_entry_c_when_entry_a_fails_after_closure() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let sec_a0 = format!(
        "## 玩法总则\n{}\n开启星环誓约主控规则时必须宣读「MECH-A-U00-H-MARKER」并占组 H。",
        "【玩法机制】星环誓约前置筹码清点、入场仪式与开局站位约束细则说明。".repeat(4)
    );
    let sec_a1 = format!(
        "## 违约反噬\n{}\n违约离席者触发「MECH-A-U01-G-MARKER」并占组 G。",
        "【玩法机制】违约结算、筹码没收比例与反噬持续回合的完整条款。".repeat(4)
    );
    let full_a = format!("{sec_a0}\n\n{sec_a1}");

    // Entry A: multi-unit `gameplay_mechanics` entry where explicitly selected `A#u00` occupies
    // group `H`, while closure sibling `A#u01` occupies group `G`.
    let entry_a = make_entry(
        "互斥竞争书",
        700,
        "玩法机制：星环誓约",
        &["禁忌赌契"],
        &full_a,
        false,
    );

    // Entry B: skill occupying group `G` (highest ranked in deterministic slate).
    let mut entry_b = make_entry(
        "互斥竞争书",
        701,
        "文风指令：星陨赌局主控法则",
        &["星陨赌局"],
        "文风与叙事规范：启用星陨赌局主控叙述模式「SKILL-B-G-MARKER」，保持冷静旁白。",
        true,
    );
    entry_b.inclusion_group = "G".to_string();
    refresh_entry_derived_fields(&mut entry_b, false);

    // Entry C: skill occupying group `H` (ranked below `A#u00` in deterministic slate).
    let mut entry_c = make_entry(
        "互斥竞争书",
        702,
        "文风指令：月影协议叙事法",
        &["月影协议"],
        "文风与叙事规范：启用月影协议叙述模式「SKILL-C-H-MARKER」，维持克制留白节奏。",
        false,
    );
    entry_c.inclusion_group = "H".to_string();
    refresh_entry_derived_fields(&mut entry_c, false);

    wi_repo
        .put_book(
            "互斥竞争书",
            1,
            vec![entry_a.clone(), entry_b.clone(), entry_c.clone()],
        )
        .await;

    let a0_start = full_a.find(&sec_a0).unwrap();
    let a0_end = a0_start + sec_a0.len();
    let a1_start = full_a.find(&sec_a1).unwrap();
    let a1_end = a1_start + sec_a1.len();

    let bundle_a = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "互斥竞争书".to_string(),
            uid: 700,
            content_sha256: entry_a.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星环誓约玩法机制。".to_string(),
            disambiguation_hints: vec!["星环誓约主控规则".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "互斥竞争书#700#u00:mechanics".to_string(),
                book_name: "互斥竞争书".to_string(),
                uid: 700,
                content_sha256: entry_a.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: "H".to_string(),
                title: "星环誓约主控规则 · 玩法总则".to_string(),
                compact_text: "星环誓约主控规则开局简略摘要。".to_string(),
                activation_condition: "开启星环誓约主控规则时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["星陨赌局".to_string(), "星环誓约主控规则".to_string()],
                byte_start: a0_start,
                byte_end: a0_end,
                token_count: estimate_tokens_fast(&full_a[a0_start..a0_end]),
            },
            CompiledUnit {
                unit_id: "互斥竞争书#700#u01:mechanics".to_string(),
                book_name: "互斥竞争书".to_string(),
                uid: 700,
                content_sha256: entry_a.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: "G".to_string(),
                title: "违约反噬条款".to_string(),
                compact_text: "违约清算简略摘要。".to_string(),
                activation_condition: "违约离席清算时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["违约清算".to_string()],
                byte_start: a1_start,
                byte_end: a1_end,
                token_count: estimate_tokens_fast(&full_a[a1_start..a1_end]),
            },
        ],
        triples: Vec::new(),
    };

    let bundle_b = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "互斥竞争书".to_string(),
            uid: 701,
            content_sha256: entry_b.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_b.content.clone(),
            disambiguation_hints: vec!["星陨赌局".to_string(), "星环誓约主控规则".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "互斥竞争书#701#u00:rule".to_string(),
            book_name: "互斥竞争书".to_string(),
            uid: 701,
            content_sha256: entry_b.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "rule".to_string(),
            domain_slot: "prose_style".to_string(),
            exclusive_group: "G".to_string(),
            title: "星陨赌局主控法则".to_string(),
            compact_text: entry_b.content.clone(),
            activation_condition: "开启星陨赌局与星环誓约主控规则时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["星陨赌局".to_string(), "星环誓约主控规则".to_string()],
            byte_start: 0,
            byte_end: entry_b.content.len(),
            token_count: entry_b.token_count,
        }],
        triples: Vec::new(),
    };

    let bundle_c = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "互斥竞争书".to_string(),
            uid: 702,
            content_sha256: entry_c.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_c.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "互斥竞争书#702#u00:rule".to_string(),
            book_name: "互斥竞争书".to_string(),
            uid: 702,
            content_sha256: entry_c.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "rule".to_string(),
            domain_slot: "prose_style".to_string(),
            exclusive_group: "H".to_string(),
            title: "月影协议叙事法".to_string(),
            compact_text: entry_c.content.clone(),
            activation_condition: "核验月影协议时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["月影协议".to_string()],
            byte_start: 0,
            byte_end: entry_c.content.len(),
            token_count: entry_c.token_count,
        }],
        triples: Vec::new(),
    };

    let manifest = CompiledBookManifest {
        book_name: "互斥竞争书".to_string(),
        book_revision: 1,
        book_role: "skill".to_string(),
        domain_summary: "星环誓约、星陨赌局与月影协议规则集".to_string(),
        skill_slots: vec!["gameplay_mechanics".to_string(), "prose_style".to_string()],
        entity_count: 0,
        compiled_entry_count: 3,
        updated_at_ms: 1_700_000_000_000,
    };

    compiler_repo
        .upsert_compiled_book_bundles(vec![bundle_a, bundle_b, bundle_c], Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let user_input = "我们开启星陨赌局并启用星环誓约主控规则，同时核验月影协议。".to_string();

    let b_id = "互斥竞争书#701#u00:rule";
    let a0_id = "互斥竞争书#700#u00:mechanics";
    let a1_id = "互斥竞争书#700#u01:mechanics";
    let c_id = "互斥竞争书#702#u00:rule";

    // Path 1: LLM Reconstructor selects [B(G), A#u00(H), C(H)] in that exact order.
    // Also assert the candidate slate itself ranks `B > A#u00 > C` so the deterministic path
    // below exercises the exact same competition order.
    let llm_selects_b_a0_c = MockCompilerLlm::new(move |req| {
        let slate_ids = extract_slate_unit_ids(&req.user_prompt);
        let pos_b = slate_ids
            .iter()
            .position(|id| id == b_id)
            .expect("B must be in candidate slate");
        let pos_a0 = slate_ids
            .iter()
            .position(|id| id == a0_id)
            .expect("A#u00 must be in candidate slate");
        let pos_c = slate_ids
            .iter()
            .position(|id| id == c_id)
            .expect("C must be in candidate slate");
        assert!(
            pos_b < pos_a0 && pos_a0 < pos_c,
            "deterministic slate order must satisfy B > A#u00 > C; got {slate_ids:?}"
        );

        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [b_id, a0_id, c_id],
                "selected_references": [],
                "need_verbatim_spans": [a0_id],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 200,
            completion_tokens: 60,
        })
    });

    let res_llm = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "互斥竞争书".to_string())],
                user_input: user_input.clone(),
                token_budget: 4000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm_selects_b_a0_c),
        )
        .await
        .expect("LLM path [B(G), A#u00(H), C(H)] succeeds");

    // Path 2: Deterministic local fallback path (ranked in order `B > A#u00 > C`).
    let res_local = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "互斥竞争书".to_string())],
                user_input,
                token_budget: 4000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("deterministic local path [B(G), A#u00(H), C(H)] succeeds");

    for (label, res) in [("LLM path", &res_llm), ("deterministic local path", &res_local)] {
        assert_eq!(
            res.brief.included_unit_ids,
            vec![b_id.to_string(), c_id.to_string()],
            "{label}: B must win G, A (u00+u01) must fail atomically on G without poisoning H, and C must win H; got {:?}",
            res.brief.included_unit_ids
        );
        assert!(
            res.brief.text.contains("SKILL-B-G-MARKER")
                && res.brief.text.contains("SKILL-C-H-MARKER"),
            "{label}: <scene_brief> must include BOTH B and C: {}",
            res.brief.text
        );
        assert!(
            !res.brief.text.contains("MECH-A-U00-H-MARKER")
                && !res.brief.text.contains("MECH-A-U01-G-MARKER")
                && !res.brief.text.contains("星环誓约主控规则开局简略摘要")
                && !res.brief.text.contains("违约清算简略摘要"),
            "{label}: <scene_brief> must include NEITHER A#u00 nor A#u01: {}",
            res.brief.text
        );
        assert!(
            !res.brief.included_unit_ids.iter().any(|id| id == a0_id || id == a1_id),
            "{label}: neither A#u00 nor A#u01 may be included: {:?}",
            res.brief.included_unit_ids
        );
        assert!(
            res.trace.verbatim_spans_fetched.is_empty(),
            "{label}: dropped entry A must not survive into verbatim fetch: {:?}",
            res.trace.verbatim_spans_fetched
        );
        assert!(
            res.trace.diagnostics.iter().any(|d| d.contains(
                "planner post_closure_atomic_exclusivity_dropped_entry: 互斥竞争书#700 (conflict on group=G)"
            )),
            "{label}: expected atomic exclusivity drop diagnostic for A#700, got: {:?}",
            res.trace.diagnostics
        );
    }
}

// ============================================================================
// Real-World Scale, Chinese FTS Clause Segmentation & Safe Verbatim Promotion
// ============================================================================

#[tokio::test]
async fn scale_coarse_prefilter_handles_1500_sensory_units_under_500ms_with_zero_leak() {
    use std::time::{Duration, Instant};

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut raw_entries = Vec::<WorldEntry>::with_capacity(1502);
    let mut bundles = Vec::<CompiledEntryBundle>::with_capacity(1502);

    // Seed 1,500 distinct `sensory_craft` entries/units in the same `sensory_craft` slot
    // (mix of `constant: true` and mundane key triggers `"鞋子"` / `"冷雨"`). Without the
    // two-stage coarse prefilter, pairwise O(N^2) skill dedup + full-corpus scoring would stall.
    for idx in 1..=1500_i64 {
        let is_constant = idx % 2 == 0;
        let content = format!(
            "【五感描写引擎#{idx}】放大赤足足踝丝袜光影细节与微距呼吸节奏，样本编号 SENSORY_LEAK_{idx}。"
        );
        let entry = make_entry(
            "超大规模书",
            idx,
            &format!("五感描写引擎#{idx}"),
            &["鞋子", "冷雨"],
            &content,
            is_constant,
        );
        bundles.push(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "超大规模书".to_string(),
                uid: idx,
                content_sha256: entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: vec![CompiledUnit {
                unit_id: format!("超大规模书#{idx}#u00:sensory_rule"),
                book_name: "超大规模书".to_string(),
                uid: idx,
                content_sha256: entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "sensory_rule".to_string(),
                domain_slot: "sensory_craft".to_string(),
                exclusive_group: "skill:sensory_craft".to_string(),
                title: format!("五感描写引擎#{idx}"),
                compact_text: content,
                activation_condition: "仅在明确亲密感官特写场景触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["鞋子".to_string(), "冷雨".to_string()],
                byte_start: 0,
                byte_end: entry.content.len(),
                token_count: entry.token_count,
            }],
            triples: Vec::new(),
        });
        raw_entries.push(entry);
    }

    // Add 1 valid character entry (`阿米娅`).
    let amiya_content = "阿米娅是罗德岛公开领袖，源石技艺出众，总是温柔而坚定地守护同伴。";
    let amiya_entry = make_entry(
        "超大规模书",
        9000,
        "阿米娅",
        &["阿米娅"],
        amiya_content,
        false,
    );
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "超大规模书".to_string(),
            uid: 9000,
            content_sha256: amiya_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: amiya_content.to_string(),
            disambiguation_hints: vec!["罗德岛".to_string(), "干员".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "超大规模书#9000#u00:core".to_string(),
            book_name: "超大规模书".to_string(),
            uid: 9000,
            content_sha256: amiya_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "character_profile".to_string(),
            exclusive_group: String::new(),
            title: "阿米娅".to_string(),
            compact_text: amiya_content.to_string(),
            activation_condition: "提及阿米娅或罗德岛领袖时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["阿米娅".to_string()],
            byte_start: 0,
            byte_end: amiya_entry.content.len(),
            token_count: amiya_entry.token_count,
        }],
        triples: Vec::new(),
    });
    raw_entries.push(amiya_entry);

    // Add 1 multi-unit `gameplay_mechanics` entry to confirm on-demand sibling hydration
    // preserves atomic rule closure even when the coarse prefilter caps initial mechanics to 1 unit.
    let mech_s0 = "【玩法机制】深渊掷骰起手式：进入深渊赌局时先投入两枚魂筹（MECH_SIB_0）。";
    let mech_s1 = "【玩法机制】深渊掷骰结算式：双六触发倍增反噬并锁定退场通道（MECH_SIB_1）。";
    let mech_full = format!("{mech_s0}\n\n{mech_s1}");
    let mech_entry = make_entry(
        "超大规模书",
        9001,
        "深渊掷骰机制",
        &["深渊掷骰"],
        &mech_full,
        false,
    );
    let m0_start = mech_full.find(mech_s0).unwrap();
    let m0_end = m0_start + mech_s0.len();
    let m1_start = mech_full.find(mech_s1).unwrap();
    let m1_end = m1_start + mech_s1.len();
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "超大规模书".to_string(),
            uid: 9001,
            content_sha256: mech_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "深渊掷骰完整双阶段玩法机制。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "超大规模书#9001#u00:mechanics".to_string(),
                book_name: "超大规模书".to_string(),
                uid: 9001,
                content_sha256: mech_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: String::new(),
                title: "深渊掷骰 · 起手".to_string(),
                compact_text: mech_s0.to_string(),
                activation_condition: "开启深渊赌局时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["深渊赌局".to_string()],
                byte_start: m0_start,
                byte_end: m0_end,
                token_count: estimate_tokens_fast(mech_s0),
            },
            CompiledUnit {
                unit_id: "超大规模书#9001#u01:mechanics".to_string(),
                book_name: "超大规模书".to_string(),
                uid: 9001,
                content_sha256: mech_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: String::new(),
                title: "深渊掷骰 · 结算".to_string(),
                compact_text: mech_s1.to_string(),
                activation_condition: "深渊掷骰结算时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["双六结算".to_string()],
                byte_start: m1_start,
                byte_end: m1_end,
                token_count: estimate_tokens_fast(mech_s1),
            },
        ],
        triples: Vec::new(),
    });
    raw_entries.push(mech_entry);

    let manifest = CompiledBookManifest {
        book_name: "超大规模书".to_string(),
        book_revision: 1,
        book_role: "mixed".to_string(),
        domain_summary: "1500条感官引擎 + 角色 + 玩法机制压测书".to_string(),
        skill_slots: vec!["sensory_craft".to_string(), "gameplay_mechanics".to_string()],
        entity_count: 1,
        compiled_entry_count: raw_entries.len(),
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo.put_book("超大规模书", 1, raw_entries).await;
    compiler_repo
        .upsert_compiled_book_bundles(bundles, Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // 1. Ordinary turn mentioning mundane sensory traps (`冷雨`, `鞋子`) + `阿米娅`.
    let start = Instant::now();
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "超大规模书".to_string())],
                user_input: "窗外下着冷雨，我穿好鞋子去找阿米娅汇报今日事务。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("1500-unit scale plan succeeds");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(500),
        "plan_world_context on 1500 sensory units must finish in <500ms, took {:?}",
        elapsed
    );
    assert!(
        res.trace.local_stage_ms < 500,
        "local_stage_ms must stay <500ms, got {}ms",
        res.trace.local_stage_ms
    );
    assert!(
        res.brief
            .included_unit_ids
            .contains(&"超大规模书#9000#u00:core".to_string()),
        "valid character 阿米娅 must be recalled: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        !res.brief
            .included_unit_ids
            .iter()
            .any(|id| id.contains("sensory_rule")),
        "zero sensory_craft units may leak into ordinary scene: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        !res.brief.text.contains("SENSORY_LEAK_"),
        "zero sensory text may leak into <scene_brief>: {}",
        res.brief.text
    );

    // 2. Implicit zero-keyword mechanics trigger on the same 1,500+ unit book must STILL hydrate
    //    both mechanics sibling units via atomic closure!
    let mech_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "超大规模书".to_string())],
                user_input: "我们在酒馆暗室里开启一场深渊赌局。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("implicit mechanics on >250-unit book succeeds");

    assert!(
        mech_res
            .brief
            .included_unit_ids
            .contains(&"超大规模书#9001#u00:mechanics".to_string())
            && mech_res
                .brief
                .included_unit_ids
                .contains(&"超大规模书#9001#u01:mechanics".to_string()),
        "coarse prefilter must still hydrate sibling mechanics units for atomic closure: {:?}",
        mech_res.brief.included_unit_ids
    );
    assert!(
        mech_res.brief.text.contains("MECH_SIB_0") && mech_res.brief.text.contains("MECH_SIB_1"),
        "both mechanics siblings must appear in <scene_brief>: {}",
        mech_res.brief.text
    );
}

#[test]
fn fts_query_builder_segments_chinese_clauses_and_prioritizes_quoted_phrases() {
    use crate::services::world_compiler_service::planner::build_query_signals;

    // 1. Arknights zero-keyword Nian query: clean Chinese content words without garbage 4-grams.
    let nian_req = PlannedWorldContextRequest {
        user_input: "罗德岛上那位银白披肩长发带赤红挑染、总吐槽食堂做的是锤子菜、在婆山镇画里靠什么战胜了夕？"
            .to_string(),
        ..Default::default()
    };
    let nian_sig = build_query_signals(&nian_req);
    assert!(
        nian_sig.fts_terms.len() <= 18,
        "FTS query terms must be capped at 18, got {}: {:?}",
        nian_sig.fts_terms.len(),
        nian_sig.fts_terms
    );
    for required in ["婆山镇", "锤子菜", "罗德岛", "挑染"] {
        assert!(
            nian_sig.fts_terms.iter().any(|t| t == required),
            "expected clean Chinese content term `{required}` in {:?}",
            nian_sig.fts_terms
        );
    }
    assert!(
        nian_sig
            .fts_terms
            .iter()
            .any(|t| t == "赤红" || t.contains("赤红")),
        "expected `赤红` content term/trigram in {:?}",
        nian_sig.fts_terms
    );
    for garbage in ["上那位银", "那位银白", "做的是锤", "的是锤子"] {
        assert!(
            !nian_sig.fts_terms.iter().any(|t| t == garbage),
            "cross-particle garbage 4-gram `{garbage}` must not pollute FTS terms: {:?}",
            nian_sig.fts_terms
        );
    }

    // 2. Quoted exact phrase goes straight into Priority 1 slot (e.g. Laffey outfit name).
    let laffey_req = PlannedWorldContextRequest {
        user_input: "拉菲在「睡意满满忙碌DAY」换装里的台词是什么？".to_string(),
        ..Default::default()
    };
    let laffey_sig = build_query_signals(&laffey_req);
    assert_eq!(
        laffey_sig.fts_terms.first().map(String::as_str),
        Some("睡意满满忙碌DAY"),
        "quoted phrase must occupy FTS Priority 1 slot: {:?}",
        laffey_sig.fts_terms
    );
    assert!(
        laffey_sig.fts_terms.iter().any(|t| t == "拉菲")
            && laffey_sig.fts_terms.iter().any(|t| t == "台词"),
        "clean 2-char content words must survive alongside quoted phrase: {:?}",
        laffey_sig.fts_terms
    );

    // 3. Soft-aux 2-char nouns (`能力`) and 6-char/4-char edge 2-grams (`银白`, `长发`, `赤红`, `挑染`).
    let noun_req = PlannedWorldContextRequest {
        user_input: "阿米娅有什么武器和能力？她银白披肩长发，赤红挑染。".to_string(),
        ..Default::default()
    };
    let noun_sig = build_query_signals(&noun_req);
    for expected in ["阿米娅", "武器", "能力", "银白", "长发", "赤红", "挑染"] {
        assert!(
            noun_sig.fts_terms.iter().any(|t| t == expected),
            "expected `{expected}` in {:?}",
            noun_sig.fts_terms
        );
    }
}

#[tokio::test]
async fn safe_verbatim_promotion_admits_selected_entry_sibling_while_blocking_adversarial_bypasses() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let core_span = "拉菲（白鹰驱逐舰）：白色长发、兔耳发饰、总是犯困的白鹰初始驱逐舰。";
    let deep_voice_span = format!(
        "## 换装「睡意满满忙碌DAY」\n{}\n兔女郎限定台词原文：「指挥官，拉菲已经换好兔耳朵了……好困，先睡五分钟。」",
        "【换装语音档】兔女郎主题活动特别收录，涵盖主界面、触摸、好感度与夜间执勤多段台词细节说明。"
            .repeat(6)
    );
    let laffey_full = format!("{core_span}\n\n{deep_voice_span}");
    let laffey_entry = make_entry(
        "碧蓝航线加强版",
        435,
        "拉菲",
        &["拉菲"],
        &laffey_full,
        false,
    );
    let c_start = laffey_full.find(core_span).unwrap();
    let c_end = c_start + core_span.len();
    let v_start = laffey_full.find(&deep_voice_span).unwrap();
    let v_end = v_start + deep_voice_span.len();

    let schwarz_entry = make_entry(
        "碧蓝航线加强版",
        436,
        "黑",
        &["黑"],
        "黑是汐斯塔保镖「ADVERSARIAL_SCHWARZ_SPAN」，擅长重型弩箭。",
        false,
    );
    let sensory_entry = make_entry(
        "碧蓝航线加强版",
        437,
        "五感描写引擎：微距触觉",
        &["鞋子"],
        "【五感描写引擎】放大赤足与丝袜特写「ADVERSARIAL_SENSORY_SPAN」。",
        false,
    );
    let mut prose_a_entry = make_entry(
        "碧蓝航线加强版",
        438,
        "文风规范A",
        &["文风A"],
        "【文风规则A】保持冷峻克制节奏「PROSE_A_WINNER」。",
        true,
    );
    prose_a_entry.inclusion_group = "skill:prose_style".to_string();
    refresh_entry_derived_fields(&mut prose_a_entry, false);

    let mut prose_b_entry = make_entry(
        "碧蓝航线加强版",
        439,
        "文风规范B",
        &["文风B"],
        "【文风规则B】繁复华丽抒情独白「ADVERSARIAL_PROSE_B_CONFLICT」。",
        true,
    );
    prose_b_entry.inclusion_group = "skill:prose_style".to_string();
    refresh_entry_derived_fields(&mut prose_b_entry, false);

    let rejected_entry = make_entry(
        "碧蓝航线加强版",
        440,
        "铁血阵营档案",
        &["铁血"],
        "铁血阵营档案原文「ADVERSARIAL_EXPLICITLY_REJECTED_SPAN」。",
        false,
    );

    let bundles = vec![
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 435,
                content_sha256: laffey_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: core_span.to_string(),
                disambiguation_hints: vec!["白鹰".to_string(), "驱逐舰".to_string()],
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: vec![
                CompiledUnit {
                    unit_id: "碧蓝航线加强版#435#u00:core".to_string(),
                    book_name: "碧蓝航线加强版".to_string(),
                    uid: 435,
                    content_sha256: laffey_entry.content_sha256.clone(),
                    unit_kind: UnitKind::EntityFacet,
                    facet: "core".to_string(),
                    domain_slot: "character_profile".to_string(),
                    exclusive_group: String::new(),
                    title: "拉菲 · 核心档案".to_string(),
                    compact_text: core_span.to_string(),
                    activation_condition: "拉菲出场时触发".to_string(),
                    termination_condition: String::new(),
                    trigger_intents: vec!["拉菲".to_string()],
                    byte_start: c_start,
                    byte_end: c_end,
                    token_count: estimate_tokens_fast(core_span),
                },
                CompiledUnit {
                    unit_id: "碧蓝航线加强版#435#u53:voice".to_string(),
                    book_name: "碧蓝航线加强版".to_string(),
                    uid: 435,
                    content_sha256: laffey_entry.content_sha256.clone(),
                    unit_kind: UnitKind::EntityFacet,
                    facet: "voice".to_string(),
                    domain_slot: "character_profile".to_string(),
                    exclusive_group: String::new(),
                    title: "拉菲 · 换装「睡意满满忙碌DAY」语音".to_string(),
                    compact_text: "拉菲「睡意满满忙碌DAY」兔女郎换装语音简略摘要。".to_string(),
                    activation_condition: "追问拉菲「睡意满满忙碌DAY」兔女郎换装台词时触发"
                        .to_string(),
                    termination_condition: String::new(),
                    trigger_intents: vec![
                        "睡意满满忙碌DAY".to_string(),
                        "兔女郎".to_string(),
                    ],
                    byte_start: v_start,
                    byte_end: v_end,
                    token_count: estimate_tokens_fast(&deep_voice_span),
                },
            ],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 436,
                content_sha256: schwarz_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: schwarz_entry.content.clone(),
                disambiguation_hints: vec!["汐斯塔".to_string(), "锡兰".to_string()],
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: vec![CompiledUnit {
                unit_id: "碧蓝航线加强版#436#u00:core".to_string(),
                book_name: "碧蓝航线加强版".to_string(),
                uid: 436,
                content_sha256: schwarz_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "character_profile".to_string(),
                exclusive_group: String::new(),
                title: "黑".to_string(),
                compact_text: schwarz_entry.content.clone(),
                activation_condition: "汐斯塔保镖黑出场时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["汐斯塔".to_string()],
                byte_start: 0,
                byte_end: schwarz_entry.content.len(),
                token_count: schwarz_entry.token_count,
            }],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 437,
                content_sha256: sensory_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: sensory_entry.content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: vec![CompiledUnit {
                unit_id: "碧蓝航线加强版#437#u00:sensory_rule".to_string(),
                book_name: "碧蓝航线加强版".to_string(),
                uid: 437,
                content_sha256: sensory_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "sensory_rule".to_string(),
                domain_slot: "sensory_craft".to_string(),
                exclusive_group: "skill:sensory_craft".to_string(),
                title: "五感描写引擎：微距触觉".to_string(),
                compact_text: sensory_entry.content.clone(),
                activation_condition: "仅亲密场景触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["鞋子".to_string()],
                byte_start: 0,
                byte_end: sensory_entry.content.len(),
                token_count: sensory_entry.token_count,
            }],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 438,
                content_sha256: prose_a_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: prose_a_entry.content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: vec![CompiledUnit {
                unit_id: "碧蓝航线加强版#438#u00:rule".to_string(),
                book_name: "碧蓝航线加强版".to_string(),
                uid: 438,
                content_sha256: prose_a_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "rule".to_string(),
                domain_slot: "prose_style".to_string(),
                exclusive_group: "skill:prose_style".to_string(),
                title: "文风规范A".to_string(),
                compact_text: prose_a_entry.content.clone(),
                activation_condition: "常驻文风".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["文风A".to_string()],
                byte_start: 0,
                byte_end: prose_a_entry.content.len(),
                token_count: prose_a_entry.token_count,
            }],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 439,
                content_sha256: prose_b_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: prose_b_entry.content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: vec![CompiledUnit {
                unit_id: "碧蓝航线加强版#439#u00:rule".to_string(),
                book_name: "碧蓝航线加强版".to_string(),
                uid: 439,
                content_sha256: prose_b_entry.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "rule".to_string(),
                domain_slot: "prose_style".to_string(),
                exclusive_group: "skill:prose_style".to_string(),
                title: "文风规范B".to_string(),
                compact_text: prose_b_entry.content.clone(),
                activation_condition: "常驻文风B".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["文风B".to_string()],
                byte_start: 0,
                byte_end: prose_b_entry.content.len(),
                token_count: prose_b_entry.token_count,
            }],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 440,
                content_sha256: rejected_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: rejected_entry.content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: vec![CompiledUnit {
                unit_id: "碧蓝航线加强版#440#u00:core".to_string(),
                book_name: "碧蓝航线加强版".to_string(),
                uid: 440,
                content_sha256: rejected_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "world_lore".to_string(),
                exclusive_group: String::new(),
                title: "铁血阵营档案".to_string(),
                compact_text: rejected_entry.content.clone(),
                activation_condition: "提及铁血时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["铁血".to_string()],
                byte_start: 0,
                byte_end: rejected_entry.content.len(),
                token_count: rejected_entry.token_count,
            }],
            triples: Vec::new(),
        },
    ];

    let manifest = CompiledBookManifest {
        book_name: "碧蓝航线加强版".to_string(),
        book_revision: 1,
        book_role: "lore".to_string(),
        domain_summary: "碧蓝航线角色与换装档案".to_string(),
        skill_slots: vec!["prose_style".to_string(), "sensory_craft".to_string()],
        entity_count: 3,
        compiled_entry_count: 6,
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo
        .put_book(
            "碧蓝航线加强版",
            1,
            vec![
                laffey_entry,
                schwarz_entry,
                sensory_entry,
                prose_a_entry,
                prose_b_entry,
                rejected_entry,
            ],
        )
        .await;
    compiler_repo
        .upsert_compiled_book_bundles(bundles, Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Reconstructor selects `拉菲#435#u00:core` and `prose_a`, explicitly rejects `铁血#440`,
    // and places sibling `拉菲#435#u53:voice` + ALL 4 adversarial targets into `need_verbatim_spans`.
    let mock_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": ["碧蓝航线加强版#440#u00:core"],
                "selected_world_facts": [],
                "selected_characters": ["碧蓝航线加强版#435#u00:core"],
                "selected_skills": ["碧蓝航线加强版#438#u00:rule"],
                "selected_references": [],
                "need_verbatim_spans": [
                    "碧蓝航线加强版#435#u53:voice",
                    "碧蓝航线加强版#436#u00:core",
                    "碧蓝航线加强版#437#u00:sensory_rule",
                    "碧蓝航线加强版#439#u00:rule",
                    "碧蓝航线加强版#440#u00:core"
                ],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 240,
            completion_tokens: 80,
        })
    });

    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "碧蓝航线加强版".to_string())],
                user_input: "黑夜穿鞋子找拉菲，她在「睡意满满忙碌DAY」兔女郎换装里说了什么台词？不要管铁血和文风B。"
                    .to_string(),
                token_budget: 3000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&mock_llm),
        )
        .await
        .expect("safe verbatim promotion plan succeeds");

    // 1. Admissible sibling `u53:voice` is safely promoted and fetched verbatim!
    assert!(
        res.brief
            .included_unit_ids
            .contains(&"碧蓝航线加强版#435#u53:voice".to_string()),
        "admissible sibling u53:voice must be safely promoted into <scene_brief>: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.trace
            .verbatim_spans_fetched
            .contains(&"碧蓝航线加强版#435#u53:voice".to_string()),
        "promoted sibling u53:voice must be fetched verbatim: {:?}",
        res.trace.verbatim_spans_fetched
    );
    assert!(
        res.brief.text.contains("拉菲已经换好兔耳朵了"),
        "exact verbatim bunny-outfit voice line must appear in <scene_brief>: {}",
        res.brief.text
    );
    assert!(
        res.trace
            .diagnostics
            .iter()
            .any(|d| d == "planner verbatim_span_safely_promoted: 碧蓝航线加强版#435#u53:voice"),
        "expected safe promotion diagnostic, got: {:?}",
        res.trace.diagnostics
    );

    // 2. Quarantined, sensory, exclusivity-conflicting, and explicitly rejected units MUST stay blocked!
    for blocked_id in [
        "碧蓝航线加强版#436#u00:core",
        "碧蓝航线加强版#437#u00:sensory_rule",
        "碧蓝航线加强版#439#u00:rule",
        "碧蓝航线加强版#440#u00:core",
    ] {
        assert!(
            !res.brief.included_unit_ids.iter().any(|id| id == blocked_id),
            "adversarial unit {blocked_id} must NEVER be promoted into brief: {:?}",
            res.brief.included_unit_ids
        );
        assert!(
            !res.trace
                .verbatim_spans_fetched
                .iter()
                .any(|id| id == blocked_id),
            "adversarial unit {blocked_id} must NEVER be fetched verbatim: {:?}",
            res.trace.verbatim_spans_fetched
        );
        assert!(
            res.trace
                .diagnostics
                .iter()
                .any(|d| d == &format!("planner verbatim_span_unadmitted_rejected: {blocked_id}")),
            "expected verbatim_span_unadmitted_rejected for {blocked_id}, got: {:?}",
            res.trace.diagnostics
        );
    }
    for leaked in [
        "ADVERSARIAL_SCHWARZ_SPAN",
        "ADVERSARIAL_SENSORY_SPAN",
        "ADVERSARIAL_PROSE_B_CONFLICT",
        "ADVERSARIAL_EXPLICITLY_REJECTED_SPAN",
    ] {
        assert!(
            !res.brief.text.contains(leaked),
            "adversarial verbatim span `{leaked}` must not leak into <scene_brief>: {}",
            res.brief.text
        );
    }
}

// ============================================================================
// Elastic Ceiling, Progressive LoD, Hierarchical Rulebook Closure, and
// Multi-Facet Entry Convergence Tests
// ============================================================================

#[tokio::test]
async fn planner_recalls_zero_keyword_multi_facet_scattered_clues_among_boilerplate_entries() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut raw_entries = Vec::new();
    let mut bundles = Vec::new();

    // Seed 65 boilerplate operator entries (4 units each = 260 units > COARSE_PREFILTER_UNIT_THRESHOLD)
    // all repeating ubiquitous corpus terms (`罗德岛`, `生日`, `代号`, `炎国`, `食堂`, `干员`).
    for idx in 1..=65_i64 {
        let core_text = format!(
            "代号：常规干员{idx:02}。罗德岛登记档案，所属炎国后勤分队，生日：1月{}日。",
            (idx % 28) + 1
        );
        let app_text = format!("干员{idx:02}身穿罗德岛标准黑色制服，长发整齐束起。");
        let hist_text = format!("干员{idx:02}曾参与罗德岛边境护送任务，履历平淡稳健。");
        let voice_text = format!("干员{idx:02}经常在罗德岛食堂用餐并和干员闲聊。");
        let full = format!("{core_text}\n{app_text}\n{hist_text}\n{voice_text}");
        let entry = make_entry(
            "明日方舟压测",
            idx,
            &format!("常规干员{idx:02}"),
            &[&format!("常规干员{idx:02}")],
            &full,
            false,
        );
        let specs = [
            ("core", &core_text, vec!["罗德岛", "生日", "代号"]),
            ("appearance", &app_text, vec!["制服", "长发"]),
            ("history", &hist_text, vec!["罗德岛", "任务"]),
            ("voice", &voice_text, vec!["食堂", "干员"]),
        ];
        let mut units = Vec::with_capacity(4);
        let mut cursor = 0usize;
        for (u_idx, (facet, text, intents)) in specs.into_iter().enumerate() {
            let start = cursor + full[cursor..].find(text.as_str()).unwrap();
            let end = start + text.len();
            cursor = end;
            units.push(CompiledUnit {
                unit_id: format!("明日方舟压测#{idx}#u{u_idx:02}:{facet}"),
                book_name: "明日方舟压测".to_string(),
                uid: idx,
                content_sha256: entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: facet.to_string(),
                domain_slot: format!("entity:{facet}"),
                exclusive_group: String::new(),
                title: format!("常规干员{idx:02} · {facet}"),
                compact_text: text.clone(),
                activation_condition: format!("提及常规干员{idx:02}时触发"),
                termination_condition: String::new(),
                trigger_intents: intents.into_iter().map(str::to_string).collect(),
                byte_start: start,
                byte_end: end,
                token_count: estimate_tokens_fast(text),
            });
        }
        bundles.push(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "明日方舟压测".to_string(),
                uid: idx,
                content_sha256: entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: core_text,
                disambiguation_hints: vec!["罗德岛".to_string()],
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units,
            triples: Vec::new(),
        });
        raw_entries.push(entry);
    }

    // Target `年`-style character: literal codename `年` NEVER appears in the user's question,
    // and clues are scattered across 3 non-core facets while the birthday lives ONLY in `core`.
    let nian_core = "代号：年。炎国岁家十二代理之一，常驻罗德岛的冶金师，生日：9月9日。";
    let nian_app = "外貌特征：银白披肩长发带赤红挑染，双眸呈赤金色，常穿红黑街头外套。";
    let nian_hist = "经历记录：在婆山镇画中世界与夕对峙时，最后靠特制二踢脚破局战胜了夕。";
    let nian_voice = "日常台词：总吐槽食堂做的是锤子菜，常提起自己有个很会做菜的弟弟。";
    let nian_full = format!("{nian_core}\n{nian_app}\n{nian_hist}\n{nian_voice}");
    let nian_entry = make_entry("明日方舟压测", 999, "年", &["年", "Nian"], &nian_full, false);
    let nian_specs = [
        ("core", nian_core, vec!["岁家", "冶金师"]),
        ("appearance", nian_app, vec!["银白披肩长发", "赤红挑染"]),
        ("history", nian_hist, vec!["婆山镇", "二踢脚"]),
        ("voice", nian_voice, vec!["锤子菜", "做菜的弟弟"]),
    ];
    let mut nian_units = Vec::with_capacity(4);
    let mut cursor = 0usize;
    for (u_idx, (facet, text, intents)) in nian_specs.into_iter().enumerate() {
        let start = cursor + nian_full[cursor..].find(text).unwrap();
        let end = start + text.len();
        cursor = end;
        nian_units.push(CompiledUnit {
            unit_id: format!("明日方舟压测#999#u{u_idx:02}:{facet}"),
            book_name: "明日方舟压测".to_string(),
            uid: 999,
            content_sha256: nian_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: facet.to_string(),
            domain_slot: format!("entity:{facet}"),
            exclusive_group: String::new(),
            title: format!("年 · {facet}"),
            compact_text: text.to_string(),
            activation_condition: format!("提及年或相关{facet}特征时触发"),
            termination_condition: String::new(),
            trigger_intents: intents.into_iter().map(str::to_string).collect(),
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(text),
        });
    }
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "明日方舟压测".to_string(),
            uid: 999,
            content_sha256: nian_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: nian_core.to_string(),
            disambiguation_hints: vec!["岁家".to_string(), "炎国".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: nian_units,
        triples: Vec::new(),
    });
    raw_entries.push(nian_entry);

    // Uncorroborated single-char distractor (`夕`) triggered by "战胜了夕" in user_input.
    let dusk_text = "代号：夕。墨山孤隐水墨画师，擅以青砚造景，常居墨竹画室。";
    let dusk_entry = make_entry("明日方舟压测", 1000, "夕", &["夕"], dusk_text, false);
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "明日方舟压测".to_string(),
            uid: 1000,
            content_sha256: dusk_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: dusk_text.to_string(),
            disambiguation_hints: vec!["墨山".to_string(), "青砚".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "明日方舟压测#1000#u00:core".to_string(),
            book_name: "明日方舟压测".to_string(),
            uid: 1000,
            content_sha256: dusk_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "夕 · 核心".to_string(),
            compact_text: dusk_text.to_string(),
            activation_condition: "提及墨山画师夕时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["墨山".to_string(), "青砚".to_string()],
            byte_start: 0,
            byte_end: dusk_text.len(),
            token_count: dusk_entry.token_count,
        }],
        triples: Vec::new(),
    });
    raw_entries.push(dusk_entry);

    let manifest = CompiledBookManifest {
        book_name: "明日方舟压测".to_string(),
        book_revision: 1,
        book_role: "lore".to_string(),
        domain_summary: "65+ 常规干员 + 零关键词多面收敛测试集".to_string(),
        skill_slots: Vec::new(),
        entity_count: raw_entries.len(),
        compiled_entry_count: raw_entries.len(),
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo.put_book("明日方舟压测", 1, raw_entries).await;
    compiler_repo
        .upsert_compiled_book_bundles(bundles, Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "明日方舟压测".to_string())],
                user_input: "罗德岛上那位银白披肩长发带赤红挑染、总吐槽食堂做的是锤子菜、有个很会做菜的弟弟的炎国干员，她代号是什么？生日是哪天？在婆山镇画里最后靠什么战胜了夕？"
                    .to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("zero-keyword multi-facet scattered-clue recall succeeds");

    assert!(
        res.brief
            .included_unit_ids
            .contains(&"明日方舟压测#999#u00:core".to_string()),
        "converged entry `core` unit (birthday/codename) must be recalled: {:?}",
        res.brief.included_unit_ids
    );
    let clue_facets_included = res
        .brief
        .included_unit_ids
        .iter()
        .filter(|id| id.starts_with("明日方舟压测#999#") && !id.ends_with(":core"))
        .count();
    assert!(
        clue_facets_included >= 2,
        "at least 2 scattered clue facets of `年` must be recalled alongside `core`: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.brief.text.contains("代号：年")
            && res.brief.text.contains("9月9日")
            && res.brief.text.contains("二踢脚"),
        "brief must deliver codename `年`, birthday `9月9日`, and `二踢脚`: {}",
        res.brief.text
    );
    assert!(
        !res.brief
            .included_unit_ids
            .contains(&"明日方舟压测#1000#u00:core".to_string()),
        "uncorroborated single-char distractor `夕` must remain quarantined: {:?}",
        res.brief.included_unit_ids
    );
}

#[tokio::test]
async fn planner_compact_atomic_mechanics_vs_large_chaptered_rulebook_with_lod1_degradation() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // -------------------------------------------------------------------------
    // Part A: Compact atomic mechanics (3 units, ~480 raw tok <= 1200) ->
    // whole entry stays indivisible (all-or-nothing).
    // -------------------------------------------------------------------------
    let compact_blocks = [
        format!(
            "## 启阵条件\n{}\n硬性条件：必须手持「COMPACT-SEAL-A」踏入石阵。",
            "【短仪式总则】描述阵法起手灵气牵引、方位朝向与器物校验的紧凑规则正文。".repeat(3)
        ),
        format!(
            "## 检定流程\n{}\n硬性检定：投掷2d6叠加灵压，命中「COMPACT-DICE-B」。",
            "【短仪式检定】描述每次呼吸节拍、灵力波动判定阈值与失败修正的紧凑规则正文。".repeat(3)
        ),
        format!(
            "## 违约反噬\n{}\n硬性反噬：违约者承担「COMPACT-PENALTY-C」三日禁言。",
            "【短仪式反噬】描述仪式中断后灵脉反噬、惩罚结算与解除条件的紧凑规则正文。".repeat(3)
        ),
    ];
    let compact_full = compact_blocks.join("\n\n");
    let compact_entry = make_entry(
        "层次规则测试",
        10,
        "玩法机制：石阵契约",
        &["石阵契约"],
        &compact_full,
        false,
    );
    let mut compact_units = Vec::with_capacity(3);
    let mut cursor = 0usize;
    let compact_titles = ["石阵契约 · 启阵条件", "石阵契约 · 检定流程", "石阵契约 · 违约反噬"];
    for (idx, (block, title)) in compact_blocks.iter().zip(compact_titles.iter()).enumerate() {
        let start = cursor + compact_full[cursor..].find(block.as_str()).unwrap();
        let end = start + block.len();
        cursor = end;
        compact_units.push(CompiledUnit {
            unit_id: format!("层次规则测试#10#u{idx:02}:mechanics"),
            book_name: "层次规则测试".to_string(),
            uid: 10,
            content_sha256: compact_entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: String::new(),
            title: (*title).to_string(),
            compact_text: format!("{title}的完整压缩摘要条款，包含核心约束与执行顺序说明。"),
            activation_condition: "启动石阵契约时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["石阵契约".to_string()],
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(block),
        });
    }
    let compact_total_tokens: usize = compact_units.iter().map(|u| u.token_count).sum();
    assert!(
        compact_total_tokens <= 1200,
        "compact fixture must stay <= 1200 raw tokens, got {compact_total_tokens}"
    );

    // -------------------------------------------------------------------------
    // Part B: Large chaptered rulebook (6 chapters, ~2,500 raw tok > 1200) ->
    // core `u00` + matched chapter(s) & same-sub-module subdivisions `(part 1)/(part 2)`
    // selected WITHOUT dragging unrelated chapters, and degrades smoothly to LoD-1 under 900 tok!
    // -------------------------------------------------------------------------
    let chapter_specs = [
        (
            "白银之城规则 · 玩家身份与故事起点",
            "核心总则：玩家扮演落魄调查员，初始携带银徽与怀表「CORE-INVARIANT-U00」。",
            "核心总则：调查员身份与初始道具约束。",
            vec!["玩家身份", "白银之城"],
        ),
        (
            "白银之城规则 · 发条炼金工坊",
            "工坊章程：使用液态白银熔炼发条齿轮并校验压力阀「CHAPTER-ALCHEMY-U01」。",
            "工坊章程：液态白银发条炼金流程。",
            vec!["发条炼金", "压力阀"],
        ),
        (
            "白银之城规则 · 暗巷潜行规则 (part 1)",
            "潜行上篇：雨夜暗巷潜行须先熄灭气灯并掷隐匿检定「CHAPTER-STEALTH-P1-U02」。",
            "潜行上篇：雨夜暗巷熄灯隐匿检定。",
            vec!["暗巷潜行", "隐匿检定"],
        ),
        (
            "白银之城规则 · 暗巷潜行规则 (part 2)",
            "潜行下篇：警觉槽满三格立刻触发巡夜犬追捕与封街「CHAPTER-STEALTH-P2-U03」。",
            "潜行下篇：警觉槽满三格触发追捕封街。",
            vec!["巡夜犬", "警觉槽"],
        ),
        (
            "白银之城规则 · 议会投票程序",
            "议会细则：贵族议会须满七席方可表决关税法案「CHAPTER-COUNCIL-U04」。",
            "议会细则：七席表决关税程序。",
            vec!["贵族议会", "关税法案"],
        ),
        (
            "白银之城规则 · 远洋航线贸易",
            "贸易细则：蒸汽商船跨海货运按吨位缴纳港务税「CHAPTER-TRADE-U05」。",
            "贸易细则：跨海蒸汽商船港务税。",
            vec!["远洋航线", "港务税"],
        ),
    ];

    let mut chapter_blocks = Vec::with_capacity(chapter_specs.len());
    for (title, clause, _, _) in &chapter_specs {
        chapter_blocks.push(format!(
            "## {title}\n{}\n{clause}",
            format!(
                "【{title}详尽手册条文】记录维多利亚风格沙盒规则中的全部数值修正、地形互动、时序边界与例外判定细则说明。"
            )
            .repeat(8)
        ));
    }
    let rulebook_full = chapter_blocks.join("\n\n");
    let rulebook_entry = make_entry(
        "层次规则测试",
        22,
        "玩法机制：白银之城核心规则书",
        &["白银之城核心规则"],
        &rulebook_full,
        false,
    );
    let mut rulebook_units = Vec::with_capacity(chapter_specs.len());
    let mut rb_cursor = 0usize;
    for (idx, ((title, _, compact, intents), block)) in
        chapter_specs.iter().zip(chapter_blocks.iter()).enumerate()
    {
        let start = rb_cursor + rulebook_full[rb_cursor..].find(block.as_str()).unwrap();
        let end = start + block.len();
        rb_cursor = end;
        rulebook_units.push(CompiledUnit {
            unit_id: format!("层次规则测试#22#u{idx:02}:mechanics"),
            book_name: "层次规则测试".to_string(),
            uid: 22,
            content_sha256: rulebook_entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: String::new(),
            title: (*title).to_string(),
            compact_text: (*compact).to_string(),
            activation_condition: format!("涉及{title}时触发"),
            termination_condition: String::new(),
            trigger_intents: intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(block),
        });
    }
    let rulebook_total_tokens: usize = rulebook_units.iter().map(|u| u.token_count).sum();
    assert!(
        rulebook_total_tokens > 1200,
        "large chaptered rulebook fixture must exceed 1200 raw tokens, got {rulebook_total_tokens}"
    );

    let bundles = vec![
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "层次规则测试".to_string(),
                uid: 10,
                content_sha256: compact_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LlmCompiled,
                core_card: "石阵契约紧凑规则".to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: compact_units,
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "层次规则测试".to_string(),
                uid: 22,
                content_sha256: rulebook_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LlmCompiled,
                core_card: "白银之城六章大型规则书".to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: rulebook_units,
            triples: Vec::new(),
        },
    ];
    let manifest = CompiledBookManifest {
        book_name: "层次规则测试".to_string(),
        book_revision: 1,
        book_role: "mechanics".to_string(),
        domain_summary: "紧凑仪式与大型分章规则书对比测试".to_string(),
        skill_slots: vec!["gameplay_mechanics".to_string()],
        entity_count: 0,
        compiled_entry_count: 2,
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo
        .put_book("层次规则测试", 1, vec![compact_entry, rulebook_entry])
        .await;
    compiler_repo
        .upsert_compiled_book_bundles(bundles, Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // 1. Compact atomic mechanics: selecting ONLY u00 pulls ALL 3 units atomically.
    let select_compact_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": ["层次规则测试#10#u00:mechanics"],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 40,
        })
    });
    let compact_full_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "层次规则测试".to_string())],
                user_input: "我准备踏入石阵契约。".to_string(),
                available_context_tokens: Some(32_000),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_compact_llm),
        )
        .await
        .expect("compact full plan succeeds");
    assert_eq!(
        compact_full_res.brief.included_unit_ids,
        vec![
            "层次规则测试#10#u00:mechanics".to_string(),
            "层次规则测试#10#u01:mechanics".to_string(),
            "层次规则测试#10#u02:mechanics".to_string(),
        ]
    );
    assert!(compact_full_res.brief.text.contains("COMPACT-SEAL-A"));
    assert!(compact_full_res.brief.text.contains("COMPACT-DICE-B"));
    assert!(compact_full_res.brief.text.contains("COMPACT-PENALTY-C"));

    // Under impossibly small budget (< even 3 compact summaries), whole compact entry drops atomically (0/3).
    let compact_impossible_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "层次规则测试".to_string())],
                user_input: "我准备踏入石阵契约。".to_string(),
                token_budget: 70,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_compact_llm),
        )
        .await
        .expect("compact impossible budget plan succeeds");
    assert!(
        compact_impossible_res.brief.included_unit_ids.is_empty(),
        "compact atomic group must drop all 3 units atomically when even LoD-1 cannot fit: {:?}",
        compact_impossible_res.brief.included_unit_ids
    );

    // 2. Large chaptered rulebook: selecting `u02` (`暗巷潜行规则 (part 1)`) pulls ONLY
    //    core `u00` + `u02` + same-sub-module sibling `u03` (`(part 2)`), skipping `u01/u04/u05`!
    let select_stealth_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": ["层次规则测试#22#u02:mechanics"],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 200,
            completion_tokens: 45,
        })
    });

    let rulebook_elastic_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "层次规则测试".to_string())],
                user_input: "雨夜中我在暗巷潜行并准备做隐匿检定。".to_string(),
                available_context_tokens: Some(32_000),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_stealth_llm),
        )
        .await
        .expect("rulebook elastic plan succeeds");
    assert_eq!(rulebook_elastic_res.trace.effective_token_ceiling, 9600);
    assert_eq!(
        rulebook_elastic_res.brief.included_unit_ids,
        vec![
            "层次规则测试#22#u00:mechanics".to_string(),
            "层次规则测试#22#u02:mechanics".to_string(),
            "层次规则测试#22#u03:mechanics".to_string(),
        ],
        "large chaptered rulebook must include core u00 + matched module (u02, u03) without unrelated chapters"
    );
    assert!(rulebook_elastic_res.brief.text.contains("CORE-INVARIANT-U00"));
    assert!(rulebook_elastic_res.brief.text.contains("CHAPTER-STEALTH-P1-U02"));
    assert!(rulebook_elastic_res.brief.text.contains("CHAPTER-STEALTH-P2-U03"));
    assert!(!rulebook_elastic_res.brief.text.contains("CHAPTER-ALCHEMY-U01"));
    assert!(!rulebook_elastic_res.brief.text.contains("CHAPTER-COUNCIL-U04"));
    assert!(!rulebook_elastic_res.brief.text.contains("CHAPTER-TRADE-U05"));

    // 3. Under tight budget `token_budget: 900` (3 verbatim spans > 900 tok), verbatim degrades
    //    smoothly to LoD-1 compact (`degraded_to_compact_count > 0`) instead of dropping!
    let rulebook_tight_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "层次规则测试".to_string())],
                user_input: "雨夜中我在暗巷潜行并准备做隐匿检定。".to_string(),
                token_budget: 900,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_stealth_llm),
        )
        .await
        .expect("rulebook tight budget plan succeeds");
    assert_eq!(rulebook_tight_res.trace.effective_token_ceiling, 900);
    assert!(
        rulebook_tight_res.brief.estimated_tokens <= 900,
        "rendered brief must respect 900-token ceiling, got {}",
        rulebook_tight_res.brief.estimated_tokens
    );
    assert!(
        rulebook_tight_res.trace.degraded_to_compact_count > 0
            && !rulebook_tight_res.brief.degraded_to_compact_ids.is_empty(),
        "tight 900-token budget must smoothly degrade verbatim spans to LoD-1 compact instead of dropping: {:?}",
        rulebook_tight_res.brief
    );
    assert_eq!(
        rulebook_tight_res.brief.included_unit_ids,
        vec![
            "层次规则测试#22#u00:mechanics".to_string(),
            "层次规则测试#22#u02:mechanics".to_string(),
            "层次规则测试#22#u03:mechanics".to_string(),
        ],
        "core u00 and matched stealth module (u02, u03) must ALL survive via LoD-1 degradation"
    );
}

#[tokio::test]
async fn planner_elastic_safety_ceiling_calculation_and_trace_telemetry() {
    use crate::services::world_compiler_service::planner::resolve_effective_token_budget;

    // Direct unit checks of the elastic safety ceiling policy.
    assert_eq!(resolve_effective_token_budget(0, Some(32_000)), 9600);
    assert_eq!(resolve_effective_token_budget(0, None), 6000);
    assert_eq!(resolve_effective_token_budget(700, None), 700);
    assert_eq!(resolve_effective_token_budget(700, Some(32_000)), 700);
    assert_eq!(resolve_effective_token_budget(0, Some(4_000)), 2500);
    assert_eq!(resolve_effective_token_budget(0, Some(128_000)), 16_000);

    // End-to-end trace telemetry propagation across all 3 budget modes.
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let entry = make_entry(
        "弹性上限书",
        1,
        "阿米娅",
        &["阿米娅"],
        "阿米娅是罗德岛公开领袖，源石技艺出众。",
        false,
    );
    wi_repo.put_book("弹性上限书", 1, vec![entry]).await;
    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    let ctx_32k = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "弹性上限书".to_string())],
                user_input: "阿米娅在舰桥上整理文件。".to_string(),
                token_budget: 0,
                available_context_tokens: Some(32_000),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("32k elastic plan succeeds");
    assert_eq!(ctx_32k.trace.effective_token_ceiling, 9600);
    assert_eq!(ctx_32k.trace.degraded_to_compact_count, 0);
    assert_eq!(ctx_32k.trace.degraded_to_pointer_count, 0);

    let default_ceiling = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "弹性上限书".to_string())],
                user_input: "阿米娅在舰桥上整理文件。".to_string(),
                token_budget: 0,
                available_context_tokens: None,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("default elastic plan succeeds");
    assert_eq!(default_ceiling.trace.effective_token_ceiling, 6000);

    let explicit_700 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "弹性上限书".to_string())],
                user_input: "阿米娅在舰桥上整理文件。".to_string(),
                token_budget: 700,
                available_context_tokens: Some(32_000),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("explicit 700 plan succeeds");
    assert_eq!(explicit_700.trace.effective_token_ceiling, 700);
}

#[tokio::test]
async fn planner_large_chaptered_rulebook_conflicting_exclusive_group_drops_atomically_across_all_slots() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let chapter_titles = [
        "大规则手册 · 核心总则",
        "大规则手册 · 炼金章节",
        "大规则手册 · 战斗检定",
        "大规则手册 · 潜行章节",
        "大规则手册 · 议会章节",
        "大规则手册 · 商贸章节",
    ];
    let mut blocks = Vec::with_capacity(chapter_titles.len() + 1);
    for (idx, title) in chapter_titles.iter().enumerate() {
        blocks.push(format!(
            "## {title}\n{}\n大规则标记「LARGE-RB-CH-{idx:02}」。",
            format!("【{title}详述】长篇规则书第{idx}章详尽条文与边界数值说明正文内容。").repeat(7)
        ));
    }
    let world_fact_block = "## 附属设定\n大规则附属世界观背景「LARGE-RB-FACT-U06」。".to_string();
    blocks.push(world_fact_block);
    let full_a = blocks.join("\n\n");

    let entry_a = make_entry(
        "大规则互斥书",
        800,
        "玩法机制：大规则手册",
        &["大规则手册"],
        &full_a,
        false,
    );
    let mut entry_b = make_entry(
        "大规则互斥书",
        801,
        "胜出规则组B",
        &["大规则手册"],
        "【胜出规则组B】独占互斥组G的规则胜出标记「WINNER-B-GROUP-G」。",
        false,
    );
    entry_b.inclusion_group = "G".to_string();
    refresh_entry_derived_fields(&mut entry_b, false);

    wi_repo
        .put_book("大规则互斥书", 1, vec![entry_a.clone(), entry_b.clone()])
        .await;

    let mut units_a = Vec::with_capacity(7);
    let mut cursor = 0usize;
    for (idx, title) in chapter_titles.iter().enumerate() {
        let block = &blocks[idx];
        let start = cursor + full_a[cursor..].find(block.as_str()).unwrap();
        let end = start + block.len();
        cursor = end;
        units_a.push(CompiledUnit {
            unit_id: format!("大规则互斥书#800#u{idx:02}:mechanics"),
            book_name: "大规则互斥书".to_string(),
            uid: 800,
            content_sha256: entry_a.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            // Only chapter u02 conflicts on group "G"; u00 has empty exclusive_group!
            exclusive_group: if idx == 2 {
                "G".to_string()
            } else {
                String::new()
            },
            title: (*title).to_string(),
            compact_text: format!("{title}简略摘要。"),
            activation_condition: format!("触发{title}时启用"),
            termination_condition: String::new(),
            trigger_intents: if idx == 2 {
                vec!["大规则手册".to_string(), "战斗检定".to_string()]
            } else {
                vec!["大规则手册".to_string()]
            },
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(block),
        });
    }
    let fact_block = &blocks[6];
    let fact_start = cursor + full_a[cursor..].find(fact_block.as_str()).unwrap();
    let fact_end = fact_start + fact_block.len();
    units_a.push(CompiledUnit {
        unit_id: "大规则互斥书#800#u06:core".to_string(),
        book_name: "大规则互斥书".to_string(),
        uid: 800,
        content_sha256: entry_a.content_sha256.clone(),
        unit_kind: UnitKind::EntityFacet,
        facet: "core".to_string(),
        domain_slot: "entity:core".to_string(),
        exclusive_group: String::new(),
        title: "大规则手册 · 附属世界观".to_string(),
        compact_text: "大规则附属世界观背景「LARGE-RB-FACT-U06」。".to_string(),
        activation_condition: "提及大规则手册背景时启用".to_string(),
        termination_condition: String::new(),
        trigger_intents: vec!["大规则手册".to_string()],
        byte_start: fact_start,
        byte_end: fact_end,
        token_count: estimate_tokens_fast(fact_block),
    });

    let mech_tokens_a: usize = units_a
        .iter()
        .filter(|u| u.unit_kind == UnitKind::SkillDirective)
        .map(|u| u.token_count)
        .sum();
    assert!(
        mech_tokens_a > 1200,
        "large rulebook fixture must exceed 1200 mechanics tokens, got {mech_tokens_a}"
    );

    let bundle_a = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "大规则互斥书".to_string(),
            uid: 800,
            content_sha256: entry_a.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "大型六章规则手册。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: units_a,
        triples: Vec::new(),
    };
    let bundle_b = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "大规则互斥书".to_string(),
            uid: 801,
            content_sha256: entry_b.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_b.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "大规则互斥书#801#u00:style_rule".to_string(),
            book_name: "大规则互斥书".to_string(),
            uid: 801,
            content_sha256: entry_b.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "style_rule".to_string(),
            domain_slot: "prose_style".to_string(),
            exclusive_group: "G".to_string(),
            title: "胜出规则组B".to_string(),
            compact_text: entry_b.content.clone(),
            activation_condition: "启用胜出规则组B".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["大规则手册".to_string()],
            byte_start: 0,
            byte_end: entry_b.content.len(),
            token_count: entry_b.token_count,
        }],
        triples: Vec::new(),
    };

    let manifest = CompiledBookManifest {
        book_name: "大规则互斥书".to_string(),
        book_revision: 1,
        book_role: "mechanics".to_string(),
        domain_summary: "大型分章规则书跨槽原子互斥测试".to_string(),
        skill_slots: vec!["gameplay_mechanics".to_string(), "prose_style".to_string()],
        entity_count: 0,
        compiled_entry_count: 2,
        updated_at_ms: 1_700_000_000_000,
    };
    compiler_repo
        .upsert_compiled_book_bundles(vec![bundle_a, bundle_b], Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Reconstructor selects winning B(G), plus large chaptered rulebook A#u02(G) in skills AND
    // A's cross-slot EntityFacet A#u06:core in world_facts!
    let conflicting_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_world_facts": ["大规则互斥书#800#u06:core"],
                "selected_skills": [
                    "大规则互斥书#801#u00:style_rule",
                    "大规则互斥书#800#u02:mechanics"
                ],
                "need_verbatim_spans": [
                    "大规则互斥书#800#u00:mechanics",
                    "大规则互斥书#800#u02:mechanics"
                ]
            })
            .to_string(),
            prompt_tokens: 240,
            completion_tokens: 65,
        })
    });

    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "大规则互斥书".to_string())],
                user_input: "按大规则手册进入战斗检定环节。".to_string(),
                token_budget: 6000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&conflicting_llm),
        )
        .await
        .expect("conflicting large rulebook plan succeeds");

    assert_eq!(
        res.brief.included_unit_ids,
        vec!["大规则互斥书#801#u00:style_rule".to_string()],
        "winning B(G) must atomically drop ALL units of large chaptered rulebook A#800 across all 4 slots (u00, u02, u06:core): {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.trace.verbatim_spans_fetched.is_empty(),
        "dropped large rulebook A#800 must NOT fetch any verbatim spans: {:?}",
        res.trace.verbatim_spans_fetched
    );
    assert!(res.brief.text.contains("WINNER-B-GROUP-G"));
    assert!(!res.brief.text.contains("LARGE-RB-CH-"));
    assert!(!res.brief.text.contains("LARGE-RB-FACT-U06"));
    assert!(
        res.trace.diagnostics.iter().any(|d| {
            d == "planner post_closure_atomic_exclusivity_dropped_entry: 大规则互斥书#800 (conflict on group=G)"
        }),
        "expected full-entry atomic drop diagnostic for large rulebook #800, got: {:?}",
        res.trace.diagnostics
    );
}

#[tokio::test]
async fn p1_01_large_chaptered_rulebook_keeps_full_six_part_selected_module_intact_with_core() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Entry #901: large chaptered rulebook with:
    // - u00: core module (1 unit)
    // - u01..=u06: a single 6-part module (`攻城战体系 (part 1..6)`)
    // - u07..=u08: an unrelated 2-part module (`航海贸易 (part 1..2)`) whose u07 also strongly matches query
    let specs_901: Vec<(&str, &str, Vec<&str>)> = vec![
        ("巨典规则书 · 核心总则", "CORE-U00-RULE", vec!["巨典规则书"]),
        ("巨典规则书 · 攻城战体系 (part 1)", "SIEGE-P1-U01", vec!["攻城战"]),
        ("巨典规则书 · 攻城战体系 (part 2)", "SIEGE-P2-U02", vec!["攻城战", "云梯架设"]),
        ("巨典规则书 · 攻城战体系 (part 3)", "SIEGE-P3-U03", vec!["城墙耐久"]),
        ("巨典规则书 · 攻城战体系 (part 4)", "SIEGE-P4-U04", vec!["投石机判定"]),
        ("巨典规则书 · 攻城战体系 (part 5)", "SIEGE-P5-U05", vec!["破城冲车"]),
        ("巨典规则书 · 攻城战体系 (part 6)", "SIEGE-P6-U06", vec!["攻城善后"]),
        ("巨典规则书 · 航海贸易 (part 1)", "TRADE-P1-U07", vec!["攻城战", "航海贸易"]),
        ("巨典规则书 · 航海贸易 (part 2)", "TRADE-P2-U08", vec!["港务税"]),
    ];
    let mut blocks_901 = Vec::with_capacity(specs_901.len());
    for (title, marker, _) in &specs_901 {
        blocks_901.push(format!(
            "## {title}\n{}\n核心标记「{marker}」。",
            format!("【{title}】大型规则书章节条文与边界数值说明详述正文。").repeat(6)
        ));
    }
    let full_901 = blocks_901.join("\n\n");
    let entry_901 = make_entry(
        "模块原子规则书",
        901,
        "玩法机制：巨典规则书",
        &["巨典规则书"],
        &full_901,
        false,
    );
    let mut units_901 = Vec::with_capacity(specs_901.len());
    let mut cursor = 0usize;
    for (idx, ((title, marker, intents), block)) in
        specs_901.iter().zip(blocks_901.iter()).enumerate()
    {
        let start = cursor + full_901[cursor..].find(block.as_str()).unwrap();
        let end = start + block.len();
        cursor = end;
        units_901.push(CompiledUnit {
            unit_id: format!("模块原子规则书#901#u{idx:02}:mechanics"),
            book_name: "模块原子规则书".to_string(),
            uid: 901,
            content_sha256: entry_901.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: String::new(),
            title: (*title).to_string(),
            compact_text: format!("{title}简略摘要「{marker}」。"),
            activation_condition: format!("触发{title}时启用"),
            termination_condition: String::new(),
            trigger_intents: intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(block),
        });
    }
    let total_tokens_901: usize = units_901.iter().map(|u| u.token_count).sum();
    assert!(total_tokens_901 > 1200, "fixture #901 must exceed 1200 tokens");

    // Entry #902: large chaptered rulebook testing that an optional extra 3-part module is NOT
    // half-pulled when core (1) + selected module (3) = 4 units and 4 + 3 = 7 > cap (6).
    let specs_902: Vec<(&str, &str, Vec<&str>)> = vec![
        ("分章手册 · 核心总则", "M2-CORE-U00", vec!["分章手册"]),
        (
            "分章手册 · 潜行系统 (part 1)",
            "M2-STEALTH-P1",
            vec!["暗影潜行", "潜行系统"],
        ),
        ("分章手册 · 潜行系统 (part 2)", "M2-STEALTH-P2", vec!["阴影隐匿"]),
        ("分章手册 · 潜行系统 (part 3)", "M2-STEALTH-P3", vec!["脱离追踪"]),
        ("分章手册 · 警报系统 (part 1)", "M2-ALARM-P1", vec!["警报系统"]),
        ("分章手册 · 警报系统 (part 2)", "M2-ALARM-P2", vec!["哨塔警钟"]),
        ("分章手册 · 警报系统 (part 3)", "M2-ALARM-P3", vec!["戒严封锁"]),
    ];
    let mut blocks_902 = Vec::with_capacity(specs_902.len());
    for (title, marker, _) in &specs_902 {
        blocks_902.push(format!(
            "## {title}\n{}\n核心标记「{marker}」。",
            format!("【{title}】分章手册详细条文与判定规则完整说明正文。").repeat(6)
        ));
    }
    let full_902 = blocks_902.join("\n\n");
    let entry_902 = make_entry(
        "模块原子规则书",
        902,
        "玩法机制：分章手册",
        &["分章手册"],
        &full_902,
        false,
    );
    let mut units_902 = Vec::with_capacity(specs_902.len());
    let mut cursor_902 = 0usize;
    for (idx, ((title, marker, intents), block)) in
        specs_902.iter().zip(blocks_902.iter()).enumerate()
    {
        let start = cursor_902 + full_902[cursor_902..].find(block.as_str()).unwrap();
        let end = start + block.len();
        cursor_902 = end;
        units_902.push(CompiledUnit {
            unit_id: format!("模块原子规则书#902#u{idx:02}:mechanics"),
            book_name: "模块原子规则书".to_string(),
            uid: 902,
            content_sha256: entry_902.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: String::new(),
            title: (*title).to_string(),
            compact_text: format!("{title}简略摘要「{marker}」。"),
            activation_condition: format!("触发{title}时启用"),
            termination_condition: String::new(),
            trigger_intents: intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(block),
        });
    }
    let total_tokens_902: usize = units_902.iter().map(|u| u.token_count).sum();
    assert!(total_tokens_902 > 1200, "fixture #902 must exceed 1200 tokens");

    let bundle_901 = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "模块原子规则书".to_string(),
            uid: 901,
            content_sha256: entry_901.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "巨典规则书。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: units_901,
        triples: Vec::new(),
    };
    let bundle_902 = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "模块原子规则书".to_string(),
            uid: 902,
            content_sha256: entry_902.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "分章手册。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: units_902,
        triples: Vec::new(),
    };
    let manifest = CompiledBookManifest {
        book_name: "模块原子规则书".to_string(),
        book_revision: 1,
        book_role: "mechanics".to_string(),
        domain_summary: "大型分章规则书模块级原子闭包测试".to_string(),
        skill_slots: vec!["gameplay_mechanics".to_string()],
        entity_count: 0,
        compiled_entry_count: 2,
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo
        .put_book("模块原子规则书", 1, vec![entry_901, entry_902])
        .await;
    compiler_repo
        .upsert_compiled_book_bundles(vec![bundle_901, bundle_902], Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // 1. Selecting u02 (part 2 of 6-part module u01..=u06) must retain core u00 AND all 6 parts
    //    u01..=u06 without truncating u06 at the 6-unit cap, and must NOT half-pull u07.
    let select_u02_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": ["模块原子规则书#901#u02:mechanics"],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 200,
            completion_tokens: 40,
        })
    });
    let res_six_part = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "模块原子规则书".to_string())],
                user_input: "按巨典规则书开启攻城战并架设云梯。".to_string(),
                token_budget: 8000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_u02_llm),
        )
        .await
        .expect("six-part selected module plan succeeds");

    let expected_901: Vec<String> = (0..=6)
        .map(|idx| format!("模块原子规则书#901#u{idx:02}:mechanics"))
        .collect();
    assert_eq!(
        res_six_part.brief.included_unit_ids, expected_901,
        "core u00 and ALL 6 parts (u01..=u06) of selected module must survive intact without dropping u06 or half-pulling u07: {:?}",
        res_six_part.brief.included_unit_ids
    );
    assert!(res_six_part.brief.text.contains("CORE-U00-RULE"));
    assert!(res_six_part.brief.text.contains("SIEGE-P6-U06"));
    assert!(!res_six_part.brief.text.contains("TRADE-P1-U07"));
    assert!(!res_six_part.brief.text.contains("TRADE-P2-U08"));

    // 2. When core (1) + selected module (3) = 4 units < 6, an optional extra 3-part module
    //    (4 + 3 = 7 > 6) must NOT be partially sliced even if its first part strongly matches query.
    let select_902_u01_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": ["模块原子规则书#902#u01:mechanics"],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 200,
            completion_tokens: 40,
        })
    });
    let res_no_half_extra = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "模块原子规则书".to_string())],
                user_input: "按分章手册施展暗影潜行进入潜行系统，同时留意警报系统。".to_string(),
                token_budget: 8000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_902_u01_llm),
        )
        .await
        .expect("no-half-extra-module plan succeeds");

    let expected_902: Vec<String> = (0..=3)
        .map(|idx| format!("模块原子规则书#902#u{idx:02}:mechanics"))
        .collect();
    assert_eq!(
        res_no_half_extra.brief.included_unit_ids, expected_902,
        "optional 3-part extra module exceeding 6-unit cap must NOT be half-pulled: {:?}",
        res_no_half_extra.brief.included_unit_ids
    );
    assert!(!res_no_half_extra.brief.text.contains("M2-ALARM-P1"));
}

#[tokio::test]
async fn p1_02_coarse_prefilter_enforces_entry_exclusivity_from_unhydrated_non_mechanics_sibling() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut raw_entries = Vec::new();
    let mut bundles = Vec::new();

    // Seed 265 filler foreground units (> COARSE_PREFILTER_UNIT_THRESHOLD = 250) so coarse
    // prefilter is guaranteed to activate.
    for idx in 1..=265_i64 {
        let content = format!("冷门杂项词条{idx:03}：记录遥远荒原上第{idx}号石碑的日常风化痕迹。");
        let entry = make_entry(
            "粗筛互斥书",
            idx,
            &format!("杂项石碑{idx:03}"),
            &[&format!("杂项石碑{idx:03}")],
            &content,
            false,
        );
        bundles.push(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "粗筛互斥书".to_string(),
                uid: idx,
                content_sha256: entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: vec![CompiledUnit {
                unit_id: format!("粗筛互斥书#{idx}#u00:core"),
                book_name: "粗筛互斥书".to_string(),
                uid: idx,
                content_sha256: entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "entity:core".to_string(),
                exclusive_group: String::new(),
                title: format!("杂项石碑{idx:03} · 核心"),
                compact_text: content.clone(),
                activation_condition: format!("提及杂项石碑{idx:03}时启用"),
                termination_condition: String::new(),
                trigger_intents: vec![format!("杂项石碑{idx:03}")],
                byte_start: 0,
                byte_end: content.len(),
                token_count: entry.token_count,
            }],
            triples: Vec::new(),
        });
        raw_entries.push(entry);
    }

    // Entry A (#900, mixed-type):
    // - u00: selected `gameplay_mechanics` unit with EMPTY `exclusive_group`
    // - u01: non-mechanics `EntityFacet` sibling with `exclusive_group = "G"`, intentionally
    //   unrelated to the query & uncompressed so coarse prefilter + `hydrate_selected_entry_siblings`
    //   leave it unhydrated.
    let sec_a0 = format!(
        "## 星辰仪式总则\n{}\n硬性标记「COARSE-MECH-A-U00」。",
        "【玩法机制】星辰仪式开局站位、祭坛方位校验与灵力循环条款详述正文。".repeat(4)
    );
    let sec_a1 = "## 附带秘境风物\n荒原东侧古老观测塔的季节性星象注记「COARSE-ENTITY-A-U01」。".to_string();
    let full_a = format!("{sec_a0}\n\n{sec_a1}");
    let entry_a = make_entry(
        "粗筛互斥书",
        900,
        "玩法机制：星辰仪式",
        &["星辰仪式"],
        &full_a,
        false,
    );
    let a0_start = full_a.find(&sec_a0).unwrap();
    let a0_end = a0_start + sec_a0.len();
    let a1_start = full_a.find(&sec_a1).unwrap();
    let a1_end = a1_start + sec_a1.len();

    let bundle_a = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "粗筛互斥书".to_string(),
            uid: 900,
            content_sha256: entry_a.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星辰仪式混合条目。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "粗筛互斥书#900#u00:mechanics".to_string(),
                book_name: "粗筛互斥书".to_string(),
                uid: 900,
                content_sha256: entry_a.content_sha256.clone(),
                unit_kind: UnitKind::SkillDirective,
                facet: "mechanics".to_string(),
                domain_slot: "gameplay_mechanics".to_string(),
                exclusive_group: String::new(),
                title: "星辰仪式 · 玩法总则".to_string(),
                compact_text: "星辰仪式开局简略摘要。".to_string(),
                activation_condition: "触发星辰仪式时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["星辰仪式".to_string()],
                byte_start: a0_start,
                byte_end: a0_end,
                token_count: estimate_tokens_fast(&full_a[a0_start..a0_end]),
            },
            CompiledUnit {
                unit_id: "粗筛互斥书#900#u01:lore".to_string(),
                book_name: "粗筛互斥书".to_string(),
                uid: 900,
                content_sha256: entry_a.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "lore".to_string(),
                domain_slot: "entity:lore".to_string(),
                exclusive_group: "G".to_string(),
                title: "古老观测塔风物注记".to_string(),
                compact_text: sec_a1.clone(),
                activation_condition: "提及古老观测塔季节星象时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["古老观测塔".to_string()],
                byte_start: a1_start,
                byte_end: a1_end,
                token_count: estimate_tokens_fast(&full_a[a1_start..a1_end]),
            },
        ],
        triples: Vec::new(),
    };
    raw_entries.push(entry_a);
    bundles.push(bundle_a);

    // Entry B (#901): conflicting skill entry carrying `exclusive_group = "G"`.
    let mut entry_b = make_entry(
        "粗筛互斥书",
        901,
        "文风指令：星穹叙事法则",
        &["星辰仪式"],
        "文风规范：星辰仪式期间启用星穹独白法则「COARSE-SKILL-B-G」。",
        false,
    );
    entry_b.inclusion_group = "G".to_string();
    refresh_entry_derived_fields(&mut entry_b, false);
    let bundle_b = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "粗筛互斥书".to_string(),
            uid: 901,
            content_sha256: entry_b.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_b.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "粗筛互斥书#901#u00:rule".to_string(),
            book_name: "粗筛互斥书".to_string(),
            uid: 901,
            content_sha256: entry_b.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "rule".to_string(),
            domain_slot: "prose_style".to_string(),
            exclusive_group: "G".to_string(),
            title: "星穹叙事法则".to_string(),
            compact_text: entry_b.content.clone(),
            activation_condition: "触发星辰仪式叙事时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["星辰仪式".to_string()],
            byte_start: 0,
            byte_end: entry_b.content.len(),
            token_count: entry_b.token_count,
        }],
        triples: Vec::new(),
    };
    raw_entries.push(entry_b);
    bundles.push(bundle_b);

    let total_fg_units: usize = bundles.iter().map(|b| b.units.len()).sum();
    assert!(
        total_fg_units > 260,
        "test must cross the 250-unit coarse prefilter threshold, got {total_fg_units}"
    );

    let manifest = CompiledBookManifest {
        book_name: "粗筛互斥书".to_string(),
        book_revision: 1,
        book_role: "mixed".to_string(),
        domain_summary: "粗筛阈值以上跨类型条目原子互斥测试".to_string(),
        skill_slots: vec!["gameplay_mechanics".to_string(), "prose_style".to_string()],
        entity_count: 265,
        compiled_entry_count: raw_entries.len(),
        updated_at_ms: 1_700_000_000_000,
    };
    wi_repo.put_book("粗筛互斥书", 1, raw_entries).await;
    compiler_repo
        .upsert_compiled_book_bundles(bundles, Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Ordering 1: [B(G), A#u00("")] -> B wins G, and A must be dropped atomically despite its
    // `exclusive_group = "G"` living ONLY on unhydrated non-mechanics sibling A#u01:lore!
    let b_before_a_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [
                    "粗筛互斥书#901#u00:rule",
                    "粗筛互斥书#900#u00:mechanics"
                ],
                "need_verbatim_spans": ["粗筛互斥书#900#u00:mechanics"]
            })
            .to_string(),
            prompt_tokens: 210,
            completion_tokens: 45,
        })
    });
    let res_b_wins = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "粗筛互斥书".to_string())],
                user_input: "现在立即启动星辰仪式。".to_string(),
                token_budget: 4000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&b_before_a_llm),
        )
        .await
        .expect("coarse prefilter [B, A] succeeds");

    assert_eq!(
        res_b_wins.brief.included_unit_ids,
        vec!["粗筛互斥书#901#u00:rule".to_string()],
        "coarse prefilter must still enforce group G from unhydrated non-mechanics sibling A#u01: {:?}",
        res_b_wins.brief.included_unit_ids
    );
    assert!(res_b_wins.trace.verbatim_spans_fetched.is_empty());
    assert!(
        res_b_wins.trace.diagnostics.iter().any(|d| {
            d == "planner post_closure_atomic_exclusivity_dropped_entry: 粗筛互斥书#900 (conflict on group=G)"
        }),
        "expected authoritative full-entry conflict diagnostic, got: {:?}",
        res_b_wins.trace.diagnostics
    );

    // Ordering 2: [A#u00(""), B(G)] -> A claims group G via its unhydrated sibling A#u01:lore
    // and drops conflicting B(G).
    let a_before_b_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [
                    "粗筛互斥书#900#u00:mechanics",
                    "粗筛互斥书#901#u00:rule"
                ],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 210,
            completion_tokens: 45,
        })
    });
    let res_a_wins = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "粗筛互斥书".to_string())],
                user_input: "现在立即启动星辰仪式。".to_string(),
                token_budget: 4000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&a_before_b_llm),
        )
        .await
        .expect("coarse prefilter [A, B] succeeds");

    assert_eq!(
        res_a_wins.brief.included_unit_ids,
        vec!["粗筛互斥书#900#u00:mechanics".to_string()],
        "entry A must claim group G from unhydrated sibling A#u01 and drop B(G): {:?}",
        res_a_wins.brief.included_unit_ids
    );
    assert!(res_a_wins.brief.text.contains("COARSE-MECH-A-U00"));
    assert!(!res_a_wins.brief.text.contains("COARSE-SKILL-B-G"));
    assert!(
        res_a_wins
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("exclusive_group_enforced")),
        "expected B(G) exclusive_group_enforced drop diagnostic, got: {:?}",
        res_a_wins.trace.diagnostics
    );
}

#[tokio::test]
async fn p2_01_planner_mixed_focus_atomic_group_degrades_peripheral_siblings_before_primary_verbatim() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Compact 3-unit mechanics entry (`<= 4` units, `<= 1200` raw tokens) where all 3 units are
    // compressed so auto-verbatim fetches all 3 (`has_verbatim == true` on all 3).
    // Even with an entry keyword (`星陨仪轨`), only u00 is explicitly selected & primary-focused,
    // while u01 and u02 are closure-pulled peripheral siblings with low direct lexical evidence.
    let blocks = [
        format!(
            "## 启阵总则\n{}\n核心条款：启阵时必须手持「PRIMARY-VERBATIM-U00」立于阵眼正北。",
            "【星陨仪轨启阵正文】详述祭坛方位、灵气导入节奏、阵眼校准与初始誓词的完整条文内容。".repeat(4)
        ),
        format!(
            "## 灵压检定\n{}\n检定细则：每回合投掷2d6叠加共振值，触发「SIBLING-VERBATIM-U01」。",
            "【灵压共振检定正文】详述波动幅度、修正表阈值、双骰失衡与二次校核的完整条文内容。".repeat(4)
        ),
        format!(
            "## 违约清算\n{}\n清算细则：擅自离席者立遭反噬，触发「SIBLING-VERBATIM-U02」。",
            "【违约反噬清算正文】详述中断惩罚、灵脉封锁时长、代价抵扣与解咒步骤的完整条文内容。".repeat(4)
        ),
    ];
    let full = blocks.join("\n\n");
    let entry = make_entry(
        "混合焦距书",
        910,
        "玩法机制：星陨仪轨",
        &["星陨仪轨"],
        &full,
        false,
    );

    let unit_specs = [
        (
            "星陨仪轨 · 启阵总则",
            "启阵总则摘要：核心门槛与法阵启动顺序。",
            vec!["星陨仪轨", "启阵总则"],
        ),
        (
            "星陨仪轨 · 灵压检定",
            "灵压检定摘要：每回合投掷2d6检验共振。",
            vec!["灵压投掷", "共振阈值"],
        ),
        (
            "星陨仪轨 · 违约清算",
            "违约清算摘要：中断仪式后承担反噬惩罚。",
            vec!["反噬清算", "禁言三日"],
        ),
    ];

    let mut units = Vec::with_capacity(3);
    let mut cursor = 0usize;
    for (idx, ((title, compact, intents), block)) in
        unit_specs.iter().zip(blocks.iter()).enumerate()
    {
        let start = cursor + full[cursor..].find(block.as_str()).unwrap();
        let end = start + block.len();
        cursor = end;
        units.push(CompiledUnit {
            unit_id: format!("混合焦距书#910#u{idx:02}:mechanics"),
            book_name: "混合焦距书".to_string(),
            uid: 910,
            content_sha256: entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: String::new(),
            title: (*title).to_string(),
            compact_text: (*compact).to_string(),
            activation_condition: format!("执行{title}时启用"),
            termination_condition: String::new(),
            trigger_intents: intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(block),
        });
    }
    let total_raw_tokens: usize = units.iter().map(|u| u.token_count).sum();
    assert!(
        total_raw_tokens <= 1200,
        "compact fixture must stay <= 1200 raw tokens, got {total_raw_tokens}"
    );

    let bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "混合焦距书".to_string(),
            uid: 910,
            content_sha256: entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星陨仪轨三段紧凑玩法规则。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units,
        triples: Vec::new(),
    };
    let manifest = CompiledBookManifest {
        book_name: "混合焦距书".to_string(),
        book_revision: 1,
        book_role: "mechanics".to_string(),
        domain_summary: "混合焦距原子组渐进降级测试".to_string(),
        skill_slots: vec!["gameplay_mechanics".to_string()],
        entity_count: 0,
        compiled_entry_count: 1,
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo.put_book("混合焦距书", 1, vec![entry]).await;
    compiler_repo
        .upsert_compiled_book_bundles(vec![bundle], Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    let select_u00_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": ["混合焦距书#910#u00:mechanics"],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 35,
        })
    });

    // 1. Generous budget: all 3 units fetched and rendered at LoD-0 verbatim.
    let generous_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "混合焦距书".to_string())],
                user_input: "我现在准备启动星陨仪轨的启阵总则。".to_string(),
                token_budget: 2400,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_u00_llm),
        )
        .await
        .expect("generous mixed-focus plan succeeds");

    assert_eq!(generous_res.trace.verbatim_spans_fetched.len(), 3);
    assert_eq!(generous_res.trace.degraded_to_compact_count, 0);
    assert!(generous_res.brief.text.contains("PRIMARY-VERBATIM-U00"));
    assert!(generous_res.brief.text.contains("SIBLING-VERBATIM-U01"));
    assert!(generous_res.brief.text.contains("SIBLING-VERBATIM-U02"));

    // 2. Intermediate budget (strictly smaller than all-3-verbatim, large enough for primary u00
    //    at LoD-0 verbatim + peripheral closure siblings u01/u02 at LoD-1 compact).
    let full_verbatim_tokens = generous_res.brief.estimated_tokens;
    let intermediate_budget = (full_verbatim_tokens * 2) / 3;
    let mid_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "混合焦距书".to_string())],
                user_input: "我现在准备启动星陨仪轨的启阵总则。".to_string(),
                token_budget: intermediate_budget,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&select_u00_llm),
        )
        .await
        .expect("intermediate tight budget mixed-focus plan succeeds");

    assert_eq!(
        mid_res.brief.included_unit_ids,
        vec![
            "混合焦距书#910#u00:mechanics".to_string(),
            "混合焦距书#910#u01:mechanics".to_string(),
            "混合焦距书#910#u02:mechanics".to_string(),
        ],
        "all 3 atomic group members must remain admitted under intermediate budget"
    );
    assert!(
        mid_res.trace.degraded_to_compact_count >= 1
            && mid_res.brief.degraded_to_compact_ids.len() == 2,
        "exactly peripheral siblings u01/u02 should degrade to LoD-1 compact first, got: {:?}",
        mid_res.brief.degraded_to_compact_ids
    );
    assert!(
        !mid_res
            .brief
            .degraded_to_compact_ids
            .contains(&"混合焦距书#910#u00:mechanics".to_string()),
        "primary focus u00 must NOT degrade while peripheral siblings can absorb the budget cut: {:?}",
        mid_res.brief.degraded_to_compact_ids
    );
    assert!(
        mid_res
            .brief
            .degraded_to_compact_ids
            .contains(&"混合焦距书#910#u01:mechanics".to_string())
            && mid_res
                .brief
                .degraded_to_compact_ids
                .contains(&"混合焦距书#910#u02:mechanics".to_string())
    );
    assert!(
        mid_res.brief.text.contains("PRIMARY-VERBATIM-U00")
            && mid_res.brief.text.contains("[verbatim "),
        "primary focus u00 must remain LoD-0 verbatim: {}",
        mid_res.brief.text
    );
    assert!(
        !mid_res.brief.text.contains("SIBLING-VERBATIM-U01")
            && !mid_res.brief.text.contains("SIBLING-VERBATIM-U02")
            && mid_res.brief.text.contains("灵压检定摘要")
            && mid_res.brief.text.contains("违约清算摘要"),
        "peripheral siblings u01/u02 must render their LoD-1 compact summaries: {}",
        mid_res.brief.text
    );
}

#[tokio::test]
async fn p2_02_multi_facet_convergence_rejects_repeated_single_clue_distractor_in_favor_of_distinct_clues() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Distractor A (#920): `core` has NO query clue, while 6 multi-facet chunks ALL repeat ONE
    // single 2-char clue ("炎国"). Even without IDF downweighting (< 6 entries), per-unit
    // independent-clue convergence MUST grant ZERO bonus and NEVER co-promote `u00:core`.
    let distractor_a_facets = [
        ("core", "档案记录：青竹馆员。保管北境书库古籍名录，隐居墨林。", vec!["北境书库"]),
        ("appearance", "服饰：身着炎国翰林青袍，佩戴炎国铜牌。", vec!["炎国"]),
        ("history", "履历：常年驻守炎国京畿书馆整理炎国奏折。", vec!["炎国"]),
        ("voice", "台词：总喜欢背诵炎国旧志中的炎国掌故。", vec!["炎国"]),
        ("lore", "风物：熟知炎国南北水运与炎国粮仓分布。", vec!["炎国"]),
        ("notes", "备注：对外只谈炎国礼制与炎国风俗。", vec!["炎国"]),
        ("appendix", "附录：抄录炎国历代州郡舆图。", vec!["炎国"]),
    ];
    let distractor_a_full = distractor_a_facets
        .iter()
        .map(|(_, text, _)| *text)
        .collect::<Vec<_>>()
        .join("\n");
    let distractor_a_entry = make_entry(
        "收敛防伪书",
        920,
        "青竹馆员",
        &["青竹馆员"],
        &distractor_a_full,
        false,
    );
    let mut distractor_a_units = Vec::with_capacity(distractor_a_facets.len());
    let mut d_cursor = 0usize;
    for (idx, (facet, text, intents)) in distractor_a_facets.iter().enumerate() {
        let start = d_cursor + distractor_a_full[d_cursor..].find(*text).unwrap();
        let end = start + text.len();
        d_cursor = end;
        distractor_a_units.push(CompiledUnit {
            unit_id: format!("收敛防伪书#920#u{idx:02}:{facet}"),
            book_name: "收敛防伪书".to_string(),
            uid: 920,
            content_sha256: distractor_a_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: (*facet).to_string(),
            domain_slot: format!("entity:{facet}"),
            exclusive_group: String::new(),
            title: format!("青竹馆员 · {facet}"),
            compact_text: (*text).to_string(),
            activation_condition: "涉及北境古籍典藏时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(text),
        });
    }

    // Distractor B (#922): 6 chunks ALL repeating ONE 4-char clue ("炎国边防") which expands to
    // multiple n-grams (`union_terms.len() >= 2`), testing that greedy `independent_contributors`
    // still detects `independent_contributors == 1` and awards ZERO convergence bonus!
    let distractor_b_facets = [
        ("core", "档案记录：镇关校尉。驻守南岭烽燧，精通箭阵布防。", vec!["南岭烽燧"]),
        ("appearance", "装束：披挂炎国边防玄甲，腰悬炎国边防令牌。", vec!["炎国边防"]),
        ("history", "履历：曾统领炎国边防轻骑巡查炎国边防关隘。", vec!["炎国边防"]),
        ("voice", "台词：开口必提炎国边防军纪与炎国边防操典。", vec!["炎国边防"]),
        ("lore", "风物：记录炎国边防驿道与炎国边防烽火台。", vec!["炎国边防"]),
        ("notes", "备注：撰写炎国边防月报与炎国边防粮饷册。", vec!["炎国边防"]),
        ("appendix", "附录：整理炎国边防换防名册。", vec!["炎国边防"]),
    ];
    let distractor_b_full = distractor_b_facets
        .iter()
        .map(|(_, text, _)| *text)
        .collect::<Vec<_>>()
        .join("\n");
    let distractor_b_entry = make_entry(
        "收敛防伪书",
        922,
        "镇关校尉",
        &["镇关校尉"],
        &distractor_b_full,
        false,
    );
    let mut distractor_b_units = Vec::with_capacity(distractor_b_facets.len());
    let mut db_cursor = 0usize;
    for (idx, (facet, text, intents)) in distractor_b_facets.iter().enumerate() {
        let start = db_cursor + distractor_b_full[db_cursor..].find(*text).unwrap();
        let end = start + text.len();
        db_cursor = end;
        distractor_b_units.push(CompiledUnit {
            unit_id: format!("收敛防伪书#922#u{idx:02}:{facet}"),
            book_name: "收敛防伪书".to_string(),
            uid: 922,
            content_sha256: distractor_b_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: (*facet).to_string(),
            domain_slot: format!("entity:{facet}"),
            exclusive_group: String::new(),
            title: format!("镇关校尉 · {facet}"),
            compact_text: (*text).to_string(),
            activation_condition: "涉及南岭烽燧军务时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(text),
        });
    }

    // Target (#921): literal codename NEVER appears in the user's question; 3 distinct clues
    // live across 3 distinct facets while the answer lives ONLY in `core`.
    let target_facets = [
        (
            "core",
            "代号：星火铁匠。隐居北境炉坊的传奇铸师，独门秘技为「寒铁淬火术」。",
            vec!["北境炉坊"],
        ),
        (
            "appearance",
            "外貌：左耳垂戴着青铜狼牙坠，常年披着焦黑皮围裙。",
            vec!["青铜狼牙坠"],
        ),
        (
            "history",
            "经历：曾在霜狼峡谷独自修复崩毁的界碑。",
            vec!["霜狼峡谷"],
        ),
        (
            "voice",
            "习惯：每次打铁前都会哼唱三段古矿工谣。",
            vec!["古矿工谣"],
        ),
    ];
    let target_full = target_facets
        .iter()
        .map(|(_, text, _)| *text)
        .collect::<Vec<_>>()
        .join("\n");
    let target_entry = make_entry(
        "收敛防伪书",
        921,
        "星火铁匠",
        &["星火铁匠"],
        &target_full,
        false,
    );
    let mut target_units = Vec::with_capacity(target_facets.len());
    let mut t_cursor = 0usize;
    for (idx, (facet, text, intents)) in target_facets.iter().enumerate() {
        let start = t_cursor + target_full[t_cursor..].find(*text).unwrap();
        let end = start + text.len();
        t_cursor = end;
        target_units.push(CompiledUnit {
            unit_id: format!("收敛防伪书#921#u{idx:02}:{facet}"),
            book_name: "收敛防伪书".to_string(),
            uid: 921,
            content_sha256: target_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: (*facet).to_string(),
            domain_slot: format!("entity:{facet}"),
            exclusive_group: String::new(),
            title: format!("星火铁匠 · {facet}"),
            compact_text: (*text).to_string(),
            activation_condition: format!("提及星火铁匠{facet}特征时触发"),
            termination_condition: String::new(),
            trigger_intents: intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: start,
            byte_end: end,
            token_count: estimate_tokens_fast(text),
        });
    }

    let bundles = vec![
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "收敛防伪书".to_string(),
                uid: 920,
                content_sha256: distractor_a_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: distractor_a_facets[0].1.to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: distractor_a_units,
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "收敛防伪书".to_string(),
                uid: 922,
                content_sha256: distractor_b_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: distractor_b_facets[0].1.to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: distractor_b_units,
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "收敛防伪书".to_string(),
                uid: 921,
                content_sha256: target_entry.content_sha256.clone(),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: target_facets[0].1.to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                compiled_at_ms: 1_700_000_000_000,
            },
            units: target_units,
            triples: Vec::new(),
        },
    ];
    let manifest = CompiledBookManifest {
        book_name: "收敛防伪书".to_string(),
        book_revision: 1,
        book_role: "lore".to_string(),
        domain_summary: "重复单线索干扰项与独立多线索收敛对比测试".to_string(),
        skill_slots: Vec::new(),
        entity_count: 3,
        compiled_entry_count: 3,
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo
        .put_book(
            "收敛防伪书",
            1,
            vec![distractor_a_entry, distractor_b_entry, target_entry],
        )
        .await;
    compiler_repo
        .upsert_compiled_book_bundles(bundles, Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "收敛防伪书".to_string())],
                user_input: "我在打听一位曾在炎国边防附近出现过的工匠：左耳垂戴着青铜狼牙坠、曾在霜狼峡谷修过界碑、打铁前会哼古矿工谣，他的代号和独门秘技是什么？"
                    .to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("multi-facet convergence plan succeeds");

    assert!(
        res.brief
            .included_unit_ids
            .contains(&"收敛防伪书#921#u00:core".to_string()),
        "target entry `core` unit (codename & secret skill) must be co-promoted and included: {:?}",
        res.brief.included_unit_ids
    );
    let target_clue_count = res
        .brief
        .included_unit_ids
        .iter()
        .filter(|id| id.starts_with("收敛防伪书#921#") && !id.ends_with(":core"))
        .count();
    assert!(
        target_clue_count >= 2,
        "at least 2 distinct target clue facets must be included: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.brief.text.contains("星火铁匠") && res.brief.text.contains("寒铁淬火术"),
        "brief must deliver target codename and secret skill: {}",
        res.brief.text
    );
    assert!(
        !res.brief
            .included_unit_ids
            .contains(&"收敛防伪书#920#u00:core".to_string()),
        "6-chunk repeated 2-char clue distractor #920 must NOT co-promote its `core`: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        !res.brief
            .included_unit_ids
            .contains(&"收敛防伪书#922#u00:core".to_string()),
        "6-chunk repeated 4-char clue distractor #922 must NOT co-promote its `core`: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        !res.brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("收敛防伪书#920#")),
        "6-chunk repeated single-clue distractor #920 must NOT outrank target: {:?}",
        res.brief.included_unit_ids
    );
}

#[tokio::test]
async fn r2_p1_01_detail_question_never_bypasses_module_closure_to_half_pull_unselected_mechanics_module() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let core_block = "## 星港律典 · 核心总则\n星港律典总纲：港区实行分章管理制度，各模块按需生效「CORE-U00」。";
    let patrol_block = "## 星港律典 · 星盾巡逻\n星盾巡逻每日三班轮值，巡逻半径五十米，违规罚没三枚银币「PATROL-U01」。";
    let tax_p1 = format!(
        "## 星港律典 · 关税法典 (part 1)\n{}\n条文标记「UNSELECTED-TAX-P1」。",
        "商船入港须于日落前申报货单并按舱容比例缴纳常规关税与泊位维护费，延迟申报按日加收滞纳金。".repeat(16)
    );
    let tax_p2 = format!(
        "## 星港律典 · 关税法典 (part 2)\n{}\n条文标记「UNSELECTED-TAX-P2」。",
        "大宗矿石与炼金原料须经港务验关司二次复核封签，未获封签货物一律暂扣于外港保税货栈待查。".repeat(16)
    );
    let tax_p3 = format!(
        "## 星港律典 · 关税法典 (part 3)\n{}\n条文标记「UNSELECTED-TAX-P3」。",
        "私自改换舱单或隐匿违禁品者没收涉案货船并列入十年禁泊名录，船长与押运官连带追责。".repeat(16)
    );

    let full_rulebook = format!("{core_block}\n\n{patrol_block}\n\n{tax_p1}\n\n{tax_p2}\n\n{tax_p3}");
    let entry = make_entry(
        "机制防绕过书",
        930,
        "玩法机制：星港律典",
        &["星港律典", "星盾巡逻"],
        &full_rulebook,
        false,
    );

    let specs: [(&str, &str, &str, Vec<&str>, bool); 5] = [
        (
            "星港律典 · 核心总则",
            core_block,
            core_block,
            vec!["星港律典"],
            false,
        ),
        (
            "星港律典 · 星盾巡逻",
            patrol_block,
            patrol_block,
            vec!["星盾巡逻"],
            false,
        ),
        (
            "星港律典 · 关税法典 (part 1)",
            tax_p1.as_str(),
            "关税法典第一部分简略摘要。",
            vec!["关税法典"],
            true,
        ),
        (
            "星港律典 · 关税法典 (part 2)",
            tax_p2.as_str(),
            "关税法典第二部分简略摘要。",
            vec!["保税货栈"],
            true,
        ),
        (
            "星港律典 · 关税法典 (part 3)",
            tax_p3.as_str(),
            "关税法典第三部分简略摘要。",
            vec!["禁泊名录"],
            true,
        ),
    ];

    let mut units = Vec::with_capacity(specs.len());
    let mut cursor = 0usize;
    for (idx, (title, block, compact, intents, expect_compressed)) in specs.iter().enumerate() {
        let start = cursor + full_rulebook[cursor..].find(*block).unwrap();
        let end = start + block.len();
        cursor = end;
        let tok = estimate_tokens_fast(block);
        let compact_tok = estimate_tokens_fast(compact);
        if *expect_compressed {
            assert!(
                tok > compact_tok + 80,
                "unselected mechanics part u{idx:02} must be compressed (raw={tok}, compact={compact_tok})"
            );
        } else {
            assert!(
                tok <= compact_tok + 35,
                "selected short mechanics u{idx:02} must stay uncompressed (raw={tok}, compact={compact_tok})"
            );
        }
        units.push(CompiledUnit {
            unit_id: format!("机制防绕过书#930#u{idx:02}:mechanics"),
            book_name: "机制防绕过书".to_string(),
            uid: 930,
            content_sha256: entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "mechanics".to_string(),
            domain_slot: "gameplay_mechanics".to_string(),
            exclusive_group: String::new(),
            title: (*title).to_string(),
            compact_text: (*compact).to_string(),
            activation_condition: format!("触发{title}时启用"),
            termination_condition: String::new(),
            trigger_intents: intents.iter().map(|s| (*s).to_string()).collect(),
            byte_start: start,
            byte_end: end,
            token_count: tok,
        });
    }

    let total_tokens: usize = units.iter().map(|u| u.token_count).sum();
    assert!(units.len() > 4 && total_tokens > 1200);

    let bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "机制防绕过书".to_string(),
            uid: 930,
            content_sha256: entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星港律典大型分章规则书。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units,
        triples: Vec::new(),
    };
    let manifest = CompiledBookManifest {
        book_name: "机制防绕过书".to_string(),
        book_revision: 1,
        book_role: "mechanics".to_string(),
        domain_summary: "大型分章规则书细节问句防半拉未选模块回归测试".to_string(),
        skill_slots: vec!["gameplay_mechanics".to_string()],
        entity_count: 0,
        compiled_entry_count: 1,
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo.put_book("机制防绕过书", 1, vec![entry]).await;
    compiler_repo
        .upsert_compiled_book_bundles(vec![bundle], Some(manifest))
        .await
        .unwrap();

    let llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": ["机制防绕过书#930#u01:mechanics"],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 32,
        })
    });

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "机制防绕过书".to_string())],
                user_input: "请问星盾巡逻的具体条款和数值是多少？".to_string(),
                token_budget: 6000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm),
        )
        .await
        .expect("detail question on large rulebook succeeds");

    assert!(
        res.brief
            .included_unit_ids
            .contains(&"机制防绕过书#930#u00:mechanics".to_string())
            && res
                .brief
                .included_unit_ids
                .contains(&"机制防绕过书#930#u01:mechanics".to_string()),
        "core u00 and selected module u01 must be included: {:?}",
        res.brief.included_unit_ids
    );
    for unselected in [
        "机制防绕过书#930#u02:mechanics",
        "机制防绕过书#930#u03:mechanics",
        "机制防绕过书#930#u04:mechanics",
    ] {
        assert!(
            !res.brief.included_unit_ids.iter().any(|id| id == unselected),
            "unselected mechanics module part {unselected} must NOT be half-pulled into included_unit_ids: {:?}",
            res.brief.included_unit_ids
        );
        assert!(
            !res.trace
                .verbatim_spans_fetched
                .iter()
                .any(|id| id == unselected),
            "unselected mechanics module part {unselected} must NOT be fetched in verbatim_spans_fetched: {:?}",
            res.trace.verbatim_spans_fetched
        );
    }
    assert!(
        !res.brief.text.contains("UNSELECTED-TAX-P1")
            && !res.brief.text.contains("UNSELECTED-TAX-P2")
            && !res.brief.text.contains("UNSELECTED-TAX-P3"),
        "unselected mechanics module verbatim content must not leak into <scene_brief>: {}",
        res.brief.text
    );
}

#[tokio::test]
async fn r2_p1_02_detail_question_sibling_promotion_enforces_mutual_exclusivity_between_two_new_siblings() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let core_a = "角色档案：夜莺，驻守北塔的银发歌者。";
    let outfit_a = format!(
        "<礼服与配饰>\n{}\n裙摆内衬绣有精确暗记「OUTFIT-A-STAR-G」。\n</礼服与配饰>",
        "夜莺的晚宴银丝礼服采用深蓝天鹅绒剪裁，肩部缀有月光银链与星轨暗纹，走动时折射出柔和冷光。".repeat(8)
    );
    let full_a = format!("{core_a}\n\n{outfit_a}");
    let entry_a = make_entry("礼服互斥书", 931, "夜莺", &["夜莺"], &full_a, false);

    let core_b = "角色档案：白鹭，驻守南岸的白袍画师。";
    let outfit_b = format!(
        "<礼服与配饰>\n{}\n袖口暗扣刻有冲突暗记「OUTFIT-B-MOON-G」。\n</礼服与配饰>",
        "白鹭的晚宴礼服以象牙白素缎裁制，腰际系有浅金丝带与云纹流苏，整体线条轻盈克制而典雅。".repeat(8)
    );
    let full_b = format!("{core_b}\n\n{outfit_b}");
    let entry_b = make_entry("礼服互斥书", 932, "白鹭", &["白鹭"], &full_b, false);

    let a_outfit_start = full_a.find(&outfit_a).unwrap();
    let a_outfit_end = a_outfit_start + outfit_a.len();
    let b_outfit_start = full_b.find(&outfit_b).unwrap();
    let b_outfit_end = b_outfit_start + outfit_b.len();

    let a_outfit_tok = estimate_tokens_fast(&outfit_a);
    let b_outfit_tok = estimate_tokens_fast(&outfit_b);
    let a_outfit_compact = "夜莺银丝礼服简要轮廓。";
    let b_outfit_compact = "白鹭晚宴礼服简要轮廓。";
    assert!(a_outfit_tok > estimate_tokens_fast(a_outfit_compact) + 80);
    assert!(b_outfit_tok > estimate_tokens_fast(b_outfit_compact) + 80);

    let bundle_a = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "礼服互斥书".to_string(),
            uid: 931,
            content_sha256: entry_a.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: core_a.to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "礼服互斥书#931#u00:core".to_string(),
                book_name: "礼服互斥书".to_string(),
                uid: 931,
                content_sha256: entry_a.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "entity:core".to_string(),
                exclusive_group: String::new(),
                title: "夜莺 · 核心角色档案".to_string(),
                compact_text: core_a.to_string(),
                activation_condition: "提及夜莺时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["夜莺".to_string()],
                byte_start: 0,
                byte_end: core_a.len(),
                token_count: estimate_tokens_fast(core_a),
            },
            CompiledUnit {
                unit_id: "礼服互斥书#931#u01:outfit".to_string(),
                book_name: "礼服互斥书".to_string(),
                uid: 931,
                content_sha256: entry_a.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "outfit".to_string(),
                domain_slot: "entity:outfit".to_string(),
                exclusive_group: "G".to_string(),
                title: "夜莺 · 银丝礼服".to_string(),
                compact_text: a_outfit_compact.to_string(),
                activation_condition: "询问夜莺银丝礼服细节时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["银丝礼服".to_string(), "夜莺礼服".to_string(), "礼服".to_string()],
                byte_start: a_outfit_start,
                byte_end: a_outfit_end,
                token_count: a_outfit_tok,
            },
        ],
        triples: Vec::new(),
    };

    let bundle_b = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "礼服互斥书".to_string(),
            uid: 932,
            content_sha256: entry_b.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: core_b.to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "礼服互斥书#932#u00:core".to_string(),
                book_name: "礼服互斥书".to_string(),
                uid: 932,
                content_sha256: entry_b.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "entity:core".to_string(),
                exclusive_group: String::new(),
                title: "白鹭 · 核心角色档案".to_string(),
                compact_text: core_b.to_string(),
                activation_condition: "提及白鹭时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["白鹭".to_string()],
                byte_start: 0,
                byte_end: core_b.len(),
                token_count: estimate_tokens_fast(core_b),
            },
            CompiledUnit {
                unit_id: "礼服互斥书#932#u01:outfit".to_string(),
                book_name: "礼服互斥书".to_string(),
                uid: 932,
                content_sha256: entry_b.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "outfit".to_string(),
                domain_slot: "entity:outfit".to_string(),
                exclusive_group: "G".to_string(),
                title: "白鹭 · 晚宴礼服".to_string(),
                compact_text: b_outfit_compact.to_string(),
                activation_condition: "询问白鹭晚宴礼服细节时启用".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["礼服".to_string()],
                byte_start: b_outfit_start,
                byte_end: b_outfit_end,
                token_count: b_outfit_tok,
            },
        ],
        triples: Vec::new(),
    };

    let manifest = CompiledBookManifest {
        book_name: "礼服互斥书".to_string(),
        book_revision: 1,
        book_role: "lore".to_string(),
        domain_summary: "细节问句新晋兄弟单元互斥组冲突回归测试".to_string(),
        skill_slots: Vec::new(),
        entity_count: 2,
        compiled_entry_count: 2,
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo
        .put_book("礼服互斥书", 1, vec![entry_a, entry_b])
        .await;
    compiler_repo
        .upsert_compiled_book_bundles(vec![bundle_a, bundle_b], Some(manifest))
        .await
        .unwrap();

    let llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_characters": [
                    "礼服互斥书#931#u00:core",
                    "礼服互斥书#932#u00:core"
                ],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 36,
        })
    });

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "礼服互斥书".to_string())],
                user_input: "夜莺的银丝礼服和白鹭的礼服具体细节分别是什么？".to_string(),
                token_budget: 6000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm),
        )
        .await
        .expect("detail sibling promotion exclusivity plan succeeds");

    assert!(
        res.brief
            .included_unit_ids
            .contains(&"礼服互斥书#931#u00:core".to_string())
            && res
                .brief
                .included_unit_ids
                .contains(&"礼服互斥书#932#u00:core".to_string()),
        "both uncompressed core cards without exclusive_group should remain included: {:?}",
        res.brief.included_unit_ids
    );

    let has_a_outfit = res
        .brief
        .included_unit_ids
        .contains(&"礼服互斥书#931#u01:outfit".to_string());
    let has_b_outfit = res
        .brief
        .included_unit_ids
        .contains(&"礼服互斥书#932#u01:outfit".to_string());
    assert!(
        has_a_outfit && !has_b_outfit,
        "only the higher-ranked sibling A#u01:outfit may enter exclusive_group G; conflicting B#u01:outfit must be excluded: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.trace
            .verbatim_spans_fetched
            .contains(&"礼服互斥书#931#u01:outfit".to_string())
            && !res
                .trace
                .verbatim_spans_fetched
                .contains(&"礼服互斥书#932#u01:outfit".to_string()),
        "conflicting sibling B#u01:outfit must not even be verbatim-fetched: {:?}",
        res.trace.verbatim_spans_fetched
    );
    assert!(
        res.brief.text.contains("OUTFIT-A-STAR-G") && !res.brief.text.contains("OUTFIT-B-MOON-G"),
        "<scene_brief> must include only winning group-G sibling A and exclude conflicting B: {}",
        res.brief.text
    );
}

#[tokio::test]
async fn r2_p2_01_stale_v1_persisted_ejs_ir_auto_invalidates_and_recompiles_without_source_change() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let raw_content = "<% if (state.enabled) { %>\n雾宁代号鸦爪，隶属白银之城暗影分部，常驻旧钟楼三层情报室。\n<% } else { %>\n雾宁行踪隐秘，仅在雨夜现身货运码头。\n<% } %>";
    let entry = make_entry("旧版缓存书", 935, "雾宁", &["雾宁", "鸦爪"], raw_content, false);
    const { assert!(WORLD_IR_VERSION >= 2) };

    // Pre-populate a stale v1 persisted IR record matching the unchanged source entry in every
    // other field (content_sha256, updated_at_ms <= compiled_at_ms, role, audience, manifest rev).
    let stale_v1_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "旧版缓存书".to_string(),
            uid: 935,
            content_sha256: entry.content_sha256.clone(),
            ir_version: 1,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: raw_content.to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: entry.updated_at_ms + 5_000,
        },
        units: vec![CompiledUnit {
            unit_id: "旧版缓存书#935#u00:core".to_string(),
            book_name: "旧版缓存书".to_string(),
            uid: 935,
            content_sha256: entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "雾宁 · 核心档案".to_string(),
            compact_text: raw_content.to_string(),
            activation_condition: "提及雾宁或鸦爪时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["雾宁".to_string(), "鸦爪".to_string()],
            byte_start: 0,
            byte_end: raw_content.len(),
            token_count: entry.token_count,
        }],
        triples: Vec::new(),
    };
    let manifest = CompiledBookManifest {
        book_name: "旧版缓存书".to_string(),
        book_revision: 1,
        book_role: "lore".to_string(),
        domain_summary: "旧版 v1 EJS 缓存自动失效重编测试".to_string(),
        skill_slots: Vec::new(),
        entity_count: 1,
        compiled_entry_count: 1,
        updated_at_ms: entry.updated_at_ms + 5_000,
    };

    wi_repo.put_book("旧版缓存书", 1, vec![entry]).await;
    compiler_repo
        .upsert_compiled_book_bundles(vec![stale_v1_bundle], Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "旧版缓存书".to_string())],
                user_input: "雾宁隶属哪个分部，常驻在哪里？".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("planner auto-invalidates stale v1 IR and succeeds");

    let persisted_entries = compiler_repo
        .list_compiled_entries(&["旧版缓存书".to_string()])
        .await
        .unwrap();
    assert_eq!(persisted_entries.len(), 1);
    let rec = &persisted_entries[0];
    assert_eq!(
        rec.ir_version, WORLD_IR_VERSION,
        "stale v1 persisted IR must automatically recompile to WORLD_IR_VERSION ({WORLD_IR_VERSION})"
    );
    assert!(
        !rec.core_card.contains("<%") && !rec.core_card.contains("%>"),
        "recompiled core_card must strip EJS control boilerplate: {}",
        rec.core_card
    );
    assert!(
        rec.core_card.contains("雾宁代号鸦爪") && rec.core_card.contains("旧钟楼三层情报室"),
        "recompiled core_card must preserve natural-language facts: {}",
        rec.core_card
    );

    let persisted_units = compiler_repo
        .list_compiled_units(&["旧版缓存书".to_string()])
        .await
        .unwrap();
    assert!(!persisted_units.is_empty());
    for unit in &persisted_units {
        assert!(
            !unit.compact_text.contains("<%") && !unit.compact_text.contains("%>"),
            "recompiled unit compact_text must strip EJS control boilerplate: {}",
            unit.compact_text
        );
    }
    assert!(
        persisted_units
            .iter()
            .any(|u| u.compact_text.contains("雾宁代号鸦爪") && u.compact_text.contains("旧钟楼三层情报室")),
        "recompiled units must preserve natural-language facts: {:?}",
        persisted_units
    );

    assert!(
        !res.brief.text.contains("<%") && !res.brief.text.contains("%>"),
        "final <scene_brief> must contain no raw EJS control tags: {}",
        res.brief.text
    );
    assert!(
        res.brief.text.contains("雾宁代号鸦爪") && res.brief.text.contains("旧钟楼三层情报室"),
        "final <scene_brief> must preserve natural-language facts: {}",
        res.brief.text
    );
}

#[tokio::test]
async fn planner_auto_pins_non_global_turn_contracts_and_never_pins_global_books() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let user_anchor = make_entry(
        "魔龙角色书",
        1,
        "[强调]:user锚定",
        &[],
        "始终锚定主角身份与行动边界，禁止替用户说出对话或做出关键决策「PIN_USER_ANCHOR」。",
        true,
    );
    let status_bar_body = format!(
        "每次行动结束后必须在文末输出完整状态栏，同步时间、地点、生命值、魔力与服装状态。\n{}\n模板尾注「PIN_STATUS_BAR_FOOTER」。",
        "状态栏字段说明：时间采用纪元历法，地点精确到建筑楼层，装备栏列出手持武器与饰品，状态异常须逐条标注剩余回合数。".repeat(8)
    );
    let status_bar = make_entry(
        "魔龙角色书",
        2,
        "【魔龙·状态栏】",
        &[],
        &status_bar_body,
        true,
    );
    let filler_char = make_entry(
        "魔龙角色书",
        3,
        "阿米娅",
        &["阿米娅"],
        "阿米娅正在舰桥批阅档案。",
        false,
    );

    let global_contract = make_entry(
        "通用全局规则书",
        10,
        "[强调]:全局输出规范",
        &[],
        "每楼必须维持全局时间线并附加全局调试尾注「GLOBAL_CONTRACT_MUST_NOT_PIN」。",
        true,
    );
    let global_nsfw = make_entry(
        "人外nsfw",
        11,
        "[强调]:人外亲密描写规范",
        &[],
        "每楼必须细致刻画体温差、呼吸节奏与非人肌理触感「GLOBAL_NSFW_MUST_NOT_PIN」。",
        true,
    );

    wi_repo
        .put_book("魔龙角色书", 1, vec![user_anchor, status_bar, filler_char])
        .await;
    wi_repo
        .put_book("通用全局规则书", 1, vec![global_contract])
        .await;
    wi_repo.put_book("人外nsfw", 1, vec![global_nsfw]).await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());

    // 1. Pure-local mode on an ordinary prompt that NEVER mentions user锚定 or 状态栏.
    //    Also pass `魔龙角色书` under both Global and Character scopes to verify highest-priority
    //    scope (`Chat > Persona > Character > Global`) wins.
    let local_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![
                    (WorldBookScope::Global, "魔龙角色书".to_string()),
                    (WorldBookScope::Character, "魔龙角色书".to_string()),
                    (WorldBookScope::Global, "通用全局规则书".to_string()),
                    (WorldBookScope::Global, "人外nsfw".to_string()),
                ],
                user_input: "今天天气晴朗，我们沿着河岸慢慢散步聊聊近况吧。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("local turn_contract auto-pinning succeeds");

    assert!(
        local_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("魔龙角色书#1#")),
        "Character book `[强调]:user锚定` must be auto-pinned: {:?}",
        local_res.brief.included_unit_ids
    );
    assert!(
        local_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("魔龙角色书#2#")),
        "Character book `【魔龙·状态栏】` must be auto-pinned: {:?}",
        local_res.brief.included_unit_ids
    );
    assert!(
        local_res.brief.text.contains("PIN_USER_ANCHOR")
            && local_res.brief.text.contains("PIN_STATUS_BAR_FOOTER"),
        "pinned turn contracts (including compressed status bar verbatim tail) must survive in <scene_brief>: {}",
        local_res.brief.text
    );
    assert!(
        local_res
            .trace
            .verbatim_spans_fetched
            .iter()
            .any(|id| id.starts_with("魔龙角色书#2#")),
        "compressed pinned turn_contract status bar must be auto-fetched verbatim: {:?}",
        local_res.trace.verbatim_spans_fetched
    );
    assert!(
        !local_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("通用全局规则书#") || id.starts_with("人外nsfw#")),
        "Global book turn_contract and NSFW constant entries must NEVER be auto-pinned: {:?}",
        local_res.brief.included_unit_ids
    );
    assert!(
        !local_res.brief.text.contains("GLOBAL_CONTRACT_MUST_NOT_PIN")
            && !local_res.brief.text.contains("GLOBAL_NSFW_MUST_NOT_PIN"),
        "Global contracts / NSFW entries must not leak into <scene_brief>: {}",
        local_res.brief.text
    );

    // 2. Even if an LLM Reconstructor drops all skills and attempts to swallow them into
    //    `synthesized_craft_and_rules`, Rust auto-pins non-Global turn contracts individually.
    let forgetful_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": "全部规则一句话概括"
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 40,
        })
    });

    let llm_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![
                    (WorldBookScope::Character, "魔龙角色书".to_string()),
                    (WorldBookScope::Global, "通用全局规则书".to_string()),
                    (WorldBookScope::Global, "人外nsfw".to_string()),
                ],
                user_input: "我们坐在长椅上看云，什么规则也不用提。".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&forgetful_llm),
        )
        .await
        .expect("llm turn_contract auto-pinning succeeds");

    assert!(
        llm_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("魔龙角色书#1#"))
            && llm_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("魔龙角色书#2#")),
        "LLM Reconstructor must never be able to drop pinned non-Global turn contracts: {:?}",
        llm_res.brief.included_unit_ids
    );
    assert!(
        llm_res.brief.text.contains("PIN_USER_ANCHOR")
            && llm_res.brief.text.contains("PIN_STATUS_BAR_FOOTER"),
        "turn contracts must resist brevity synthesis and keep verbatim status bar: {}",
        llm_res.brief.text
    );
    assert!(
        !llm_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("通用全局规则书#") || id.starts_with("人外nsfw#")),
        "Global entries must remain unpinned on LLM path too: {:?}",
        llm_res.brief.included_unit_ids
    );
}

#[tokio::test]
async fn planner_sensual_turn_co_activates_same_book_sensory_charter_and_module_while_blocking_competing_book() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Book A: Modular scent encyclopedia with `#1 核心` (constant charter, intentionally without
    // situational keywords) + `#59 宿底反熏` (situational module matching the active scent scene).
    let book_a_charter = make_entry(
        "气味描写引擎鞋袜百科版v7.5",
        1,
        "气味描写引擎 · 核心总纲",
        &[],
        "【核心总纲】五感嗅觉描写必须遵循前调、中调、尾调三层递进法，结合温湿度梯度与织物纤维透气性刻画真实层次「CHARTER_A_1」。",
        true,
    );
    let book_a_module = make_entry(
        "气味描写引擎鞋袜百科版v7.5",
        59,
        "宿底反熏",
        &["旧皮鞋", "新白棉袜", "袜底"],
        "【宿底反熏模块】当角色脱下旧皮鞋露出新白棉袜并凑近轻嗅袜底气味时，细致刻画皮革鞋腔积热反熏入新棉织纹的混合余韵「MODULE_A_59」。",
        false,
    );

    // Book B: Competing global sensory engine that also matches footwear/scent cues.
    let book_b_charter = make_entry(
        "竞品足部感官引擎",
        1,
        "竞品感官引擎 · 核心总纲",
        &[],
        "【竞品总纲】通用足部与鞋袜光影嗅觉总纲「COMPETING_B_1」。",
        true,
    );
    let book_b_module = make_entry(
        "竞品足部感官引擎",
        10,
        "竞品鞋袜气味模块",
        &["皮鞋", "棉袜"],
        "【竞品鞋袜模块】围绕皮鞋与棉袜展开的通用感官氛围模板「COMPETING_B_10」。",
        false,
    );

    wi_repo
        .put_book(
            "气味描写引擎鞋袜百科版v7.5",
            1,
            vec![book_a_charter, book_a_module],
        )
        .await;
    wi_repo
        .put_book("竞品足部感官引擎", 1, vec![book_b_charter, book_b_module])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let books = vec![
        (
            WorldBookScope::Global,
            "气味描写引擎鞋袜百科版v7.5".to_string(),
        ),
        (WorldBookScope::Global, "竞品足部感官引擎".to_string()),
    ];

    // 1. Active scent RP: co-activates BOTH Book A `#1 核心` and `#59 宿底反熏` while blocking Book B.
    let sensual_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: books.clone(),
                user_input: "脱下旧皮鞋露出新白棉袜，凑近轻嗅袜底气味".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("sensual co-activation plan succeeds");

    assert!(
        sensual_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("气味描写引擎鞋袜百科版v7.5#1#")),
        "Book A constant charter `#1 核心` must co-activate alongside matched module: {:?}",
        sensual_res.brief.included_unit_ids
    );
    assert!(
        sensual_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("气味描写引擎鞋袜百科版v7.5#59#")),
        "Book A matched situational module `#59 宿底反熏` must activate: {:?}",
        sensual_res.brief.included_unit_ids
    );
    assert!(
        !sensual_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("竞品足部感官引擎#")),
        "Competing Book B sensory engine must be blocked by book-level exclusivity: {:?}",
        sensual_res.brief.included_unit_ids
    );
    assert!(
        sensual_res.brief.text.contains("CHARTER_A_1")
            && sensual_res.brief.text.contains("MODULE_A_59")
            && !sensual_res.brief.text.contains("COMPETING_B_1")
            && !sensual_res.brief.text.contains("COMPETING_B_10"),
        "<scene_brief> must include Book A charter + module and block Book B: {}",
        sensual_res.brief.text
    );

    // 2. Ordinary mundane phrasing: stays `is_sensual_turn == false` with 0 sensory leaks!
    let ordinary_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: books,
                user_input: "窗外下着冷雨，我脱下沾泥的鞋子换上干袜子".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("ordinary scene plan succeeds");

    assert!(
        ordinary_res.brief.included_unit_ids.is_empty(),
        "ordinary mundane phrasing must have 0 sensory leaks: {:?}",
        ordinary_res.brief.included_unit_ids
    );
    assert!(
        !ordinary_res.brief.text.contains("CHARTER_A_1")
            && !ordinary_res.brief.text.contains("MODULE_A_59")
            && !ordinary_res.brief.text.contains("COMPETING_B_1")
            && !ordinary_res.brief.text.contains("COMPETING_B_10"),
        "ordinary scene <scene_brief> must contain zero sensory engine text: {}",
        ordinary_res.brief.text
    );
}

#[tokio::test]
async fn planner_explicit_inclusion_group_on_sensory_entries_still_enforces_entry_level_exclusivity() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut charter_entry = make_entry(
        "显式互斥感官书",
        1,
        "五感描写引擎：总纲模式",
        &[],
        "【五感描写引擎·总纲】描写亲密感官场景的默认总纲基调「EXPLICIT_GRP_CHARTER_1」。",
        true,
    );
    charter_entry.inclusion_group = "custom:foot_tone".to_string();

    let mut mod_a = make_entry(
        "显式互斥感官书",
        2,
        "五感描写引擎：轻嗅微距流",
        &["丝袜", "足尖", "轻嗅"],
        "【五感描写引擎·轻嗅微距流】凑近轻嗅丝袜与足尖微距触碰时的细腻写实描写「EXPLICIT_GRP_MOD_2」。",
        false,
    );
    mod_a.inclusion_group = "custom:foot_tone".to_string();

    let mut mod_b = make_entry(
        "显式互斥感官书",
        3,
        "五感描写引擎：浓烈渲染流",
        &["丝袜", "足尖", "轻嗅"],
        "【五感描写引擎·浓烈渲染流】凑近轻嗅丝袜与足尖触碰时的浓烈情绪渲染风格「EXPLICIT_GRP_MOD_3」。",
        false,
    );
    mod_b.inclusion_group = "custom:foot_tone".to_string();

    wi_repo
        .put_book("显式互斥感官书", 1, vec![charter_entry, mod_a, mod_b])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    service
        .compile_books(
            &["显式互斥感官书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile succeeds");

    let units = compiler_repo
        .list_compiled_units(&["显式互斥感官书".to_string()])
        .await
        .unwrap();
    let mod_a_id = units
        .iter()
        .find(|u| u.uid == 2)
        .expect("uid 2 compiled")
        .unit_id
        .clone();
    let mod_b_id = units
        .iter()
        .find(|u| u.uid == 3)
        .expect("uid 3 compiled")
        .unit_id
        .clone();
    assert!(
        units.iter().all(|u| u.exclusive_group == "custom:foot_tone"),
        "all three entries must carry user-explicit inclusion_group: {units:?}"
    );

    let mod_a_c = mod_a_id.clone();
    let mod_b_c = mod_b_id.clone();
    let greedy_llm = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [mod_a_c, mod_b_c],
                "rejected_false_positives": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 45,
        })
    });

    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "显式互斥感官书".to_string())],
                user_input: "她赤足踩在木地板上，凑近轻嗅丝袜与足尖微距触碰。".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&greedy_llm),
        )
        .await
        .expect("explicit inclusion_group plan succeeds");

    assert_eq!(
        res.brief.included_unit_ids,
        vec![mod_a_id.clone()],
        "user-explicit inclusion_group must strictly enforce entry-level exclusivity even within the same book (dropping both competing mod_b and co-admitted constant charter): {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.brief.text.contains("EXPLICIT_GRP_MOD_2")
            && !res.brief.text.contains("EXPLICIT_GRP_MOD_3")
            && !res.brief.text.contains("EXPLICIT_GRP_CHARTER_1"),
        "<scene_brief> must include only the winning entry under explicit inclusion_group: {}",
        res.brief.text
    );
    assert!(
        res.trace
            .diagnostics
            .iter()
            .any(|d| d.contains("exclusive_group_enforced") && d.contains("custom:foot_tone")),
        "dropping same-book conflicting entries under explicit inclusion_group must be logged: {:?}",
        res.trace.diagnostics
    );
}

#[tokio::test]
async fn p1_01_turn_contract_scope_priority_chat_beats_character_on_shared_group_even_with_reverse_book_names_and_llm_selection()
{
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut char_contract = make_entry(
        "A-Character",
        1,
        "[强调]:角色级状态栏规范",
        &[],
        "每次行动结束后必须输出角色级标准状态栏「CHAR_CONTRACT_A_LOSES」。",
        true,
    );
    char_contract.inclusion_group = "shared_contract_slot".to_string();

    let mut chat_contract = make_entry(
        "Z-Chat",
        1,
        "[强调]:对话级状态栏覆盖规范",
        &[],
        "每次行动结束后必须输出对话级覆写状态栏「CHAT_CONTRACT_Z_WINS」。",
        true,
    );
    chat_contract.inclusion_group = "shared_contract_slot".to_string();

    wi_repo
        .put_book("A-Character", 1, vec![char_contract])
        .await;
    wi_repo.put_book("Z-Chat", 1, vec![chat_contract]).await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    service
        .compile_books(
            &["A-Character".to_string(), "Z-Chat".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile succeeds");

    let units = compiler_repo
        .list_compiled_units(&["A-Character".to_string(), "Z-Chat".to_string()])
        .await
        .unwrap();
    let char_unit_id = units
        .iter()
        .find(|u| u.book_name == "A-Character")
        .expect("A-Character contract compiled")
        .unit_id
        .clone();
    let chat_unit_id = units
        .iter()
        .find(|u| u.book_name == "Z-Chat")
        .expect("Z-Chat contract compiled")
        .unit_id
        .clone();

    let scoped_books = vec![
        (WorldBookScope::Character, "A-Character".to_string()),
        (WorldBookScope::Chat, "Z-Chat".to_string()),
    ];

    // 1. Pure-local mode with lexicographically reverse book names (`A-Character` < `Z-Chat`):
    //    `Chat` scope MUST beat `Character` scope on `shared_contract_slot`.
    let local_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: scoped_books.clone(),
                user_input: "今天天气不错，我们去河边散步聊天。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("local scope priority plan succeeds");

    assert_eq!(
        local_res.brief.included_unit_ids,
        vec![chat_unit_id.clone()],
        "pure-local mode must enforce Chat > Character scope priority despite reverse book names: {:?}",
        local_res.brief.included_unit_ids
    );
    assert!(
        local_res.brief.text.contains("CHAT_CONTRACT_Z_WINS")
            && !local_res.brief.text.contains("CHAR_CONTRACT_A_LOSES"),
        "pure-local <scene_brief> must include Z-Chat and exclude A-Character: {}",
        local_res.brief.text
    );
    assert!(
        local_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("exclusive_group_enforced") && d.contains("shared_contract_slot")),
        "dropping lower-scope Character contract must be logged: {:?}",
        local_res.trace.diagnostics
    );

    // 2. LLM Reconstructor explicitly selects `A-Character` while omitting `Z-Chat`:
    //    auto-pinned `Z-Chat` MUST still precede `A-Character` and claim `shared_contract_slot`.
    let char_only = char_unit_id.clone();
    let llm_selects_char_only = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [char_only],
                "rejected_false_positives": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 45,
        })
    });

    let llm_omit_chat_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: scoped_books.clone(),
                user_input: "今天天气不错，我们去河边散步聊天。".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm_selects_char_only),
        )
        .await
        .expect("llm omit-chat plan succeeds");

    assert_eq!(
        llm_omit_chat_res.brief.included_unit_ids,
        vec![chat_unit_id.clone()],
        "auto-pinned Chat contract must beat LLM-selected Character contract on shared exclusive_group: {:?}",
        llm_omit_chat_res.brief.included_unit_ids
    );
    assert!(
        llm_omit_chat_res.brief.text.contains("CHAT_CONTRACT_Z_WINS")
            && !llm_omit_chat_res
                .brief
                .text
                .contains("CHAR_CONTRACT_A_LOSES"),
        "LLM omit-chat <scene_brief> must include Z-Chat and exclude A-Character: {}",
        llm_omit_chat_res.brief.text
    );

    // 3. LLM Reconstructor explicitly selects BOTH `[A-Character, Z-Chat]` in reverse scope order:
    //    `Z-Chat` MUST still win `shared_contract_slot`.
    let char_first = char_unit_id.clone();
    let chat_second = chat_unit_id.clone();
    let llm_reverse_order = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [char_first, chat_second],
                "rejected_false_positives": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 45,
        })
    });

    let llm_reverse_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books,
                user_input: "今天天气不错，我们去河边散步聊天。".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm_reverse_order),
        )
        .await
        .expect("llm reverse-order plan succeeds");

    assert_eq!(
        llm_reverse_res.brief.included_unit_ids,
        vec![chat_unit_id],
        "Chat contract must beat Character contract even when LLM outputs [Character, Chat]: {:?}",
        llm_reverse_res.brief.included_unit_ids
    );
    assert!(
        llm_reverse_res.brief.text.contains("CHAT_CONTRACT_Z_WINS")
            && !llm_reverse_res.brief.text.contains("CHAR_CONTRACT_A_LOSES"),
        "LLM reverse-order <scene_brief> must include Z-Chat and exclude A-Character: {}",
        llm_reverse_res.brief.text
    );
}

#[tokio::test]
async fn p1_02_sensual_intent_rejects_mundane_ankle_deep_breath_and_cross_clause_hear_shoes() {
    let mundane_prompts = [
        "我扭伤了脚踝，去医疗室检查。",
        "她深吸一口气，开始汇报任务。",
        "我听闻了这条消息，换上鞋子出门。",
        "窗外下着冷雨，我脱下沾泥的鞋子换上干袜子",
        "我在走廊上凑近窗口看了看雨势。随后回到玄关换上鞋子出门。",
        "我脱下旧皮鞋，光脚走进浴室洗漱。",
        "我换下旧皮鞋，把破损的丝袜扔进洗衣篮。",
        "I walk barefoot on slick tiles.",
        "我点击「Click here」领取旧皮鞋。",
    ];
    for prompt in mundane_prompts {
        assert!(
            !super::planner::detect_sensual_scene_intent(&prompt.to_lowercase()),
            "mundane sentence must NOT trigger sensual intent: {prompt}"
        );
    }

    // P2-04 linear-time guard: adversarial repeated verbs separated by >18 chars from repeated nouns
    // must remain O(L) and return false without quadratic blowup.
    let adversarial_far = format!("{}{}{}", "凑近".repeat(4_000), "中".repeat(32), "鞋".repeat(4_000));
    assert!(
        !super::planner::detect_sensual_scene_intent(&adversarial_far),
        "far-separated repeated verbs and nouns must return false in linear time"
    );
    let adversarial_near = format!("{}{}{}", "凑近".repeat(4_000), "中".repeat(8), "鞋".repeat(4_000));
    assert!(
        super::planner::detect_sensual_scene_intent(&adversarial_near),
        "near-separated verbs and nouns within 18 chars must still match"
    );

    let sensual_prompts = [
        "脱下旧皮鞋露出新白棉袜，凑近轻嗅袜底气味",
        "我凑近她脚边，低头轻嗅着袜底与鞋腔里散发出的私密气味",
        "半透明触手群与螺纹触手开启带有拘束感与细腻触感的感官调教试炼",
        "She knelt to sniff his stockings.",
        "He kissed her barefoot ankle gently.",
    ];
    for prompt in sensual_prompts {
        assert!(
            super::planner::detect_sensual_scene_intent(&prompt.to_lowercase()),
            "explicit sensual/fetish sentence MUST trigger sensual intent: {prompt}"
        );
    }

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let charter = make_entry(
        "气味描写引擎鞋袜百科版v7.5",
        1,
        "气味描写引擎 · 核心总纲",
        &[],
        "【核心总纲】五感嗅觉描写必须遵循前调、中调、尾调三层递进法刻画真实层次「P102_CHARTER_1」。",
        true,
    );
    let module_scent = make_entry(
        "气味描写引擎鞋袜百科版v7.5",
        59,
        "宿底反熏",
        &["旧皮鞋", "新白棉袜", "袜底", "鞋子", "脚踝", "深吸"],
        "【宿底反熏模块】当角色脱下旧皮鞋露出新白棉袜并凑近轻嗅袜底气味时，细致刻画混合余韵「P102_MODULE_59」。",
        false,
    );

    wi_repo
        .put_book(
            "气味描写引擎鞋袜百科版v7.5",
            1,
            vec![charter, module_scent],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let books = vec![(
        WorldBookScope::Global,
        "气味描写引擎鞋袜百科版v7.5".to_string(),
    )];

    // Every mundane counterexample must emit 0 sensory craft units even with global sensory books mounted.
    for prompt in mundane_prompts {
        let res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: books.clone(),
                    user_input: prompt.to_string(),
                    use_llm_reconstructor: false,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("mundane plan succeeds");

        assert!(
            res.brief.included_unit_ids.is_empty(),
            "mundane prompt `{prompt}` must emit 0 sensory craft units, got: {:?}",
            res.brief.included_unit_ids
        );
        assert!(
            !res.brief.text.contains("P102_CHARTER_1")
                && !res.brief.text.contains("P102_MODULE_59"),
            "mundane prompt `{prompt}` must leak zero sensory engine text: {}",
            res.brief.text
        );
    }

    // Genuine sensual scent prompt co-activates both the charter and matched module.
    let sensual_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: books,
                user_input: "脱下旧皮鞋露出新白棉袜，凑近轻嗅袜底气味".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("sensual plan succeeds");

    assert!(
        sensual_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("气味描写引擎鞋袜百科版v7.5#1#"))
            && sensual_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("气味描写引擎鞋袜百科版v7.5#59#")),
        "genuine sensual prompt must co-activate charter + matched module: {:?}",
        sensual_res.brief.included_unit_ids
    );
    assert!(
        sensual_res.brief.text.contains("P102_CHARTER_1")
            && sensual_res.brief.text.contains("P102_MODULE_59"),
        "genuine sensual <scene_brief> must include both charter and module text: {}",
        sensual_res.brief.text
    );
}

#[tokio::test]
async fn p2_01_explicit_inclusion_group_named_skill_sensory_craft_still_enforces_entry_level_exclusivity()
{
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut charter_entry = make_entry(
        "显式同名感官互斥书",
        1,
        "五感描写引擎：总纲模式",
        &[],
        "【五感描写引擎·总纲】描写亲密感官场景的总纲基调「EXPLICIT_SAME_NAME_CHARTER_1」。",
        true,
    );
    charter_entry.inclusion_group = "skill:sensory_craft".to_string();

    let mut mod_a = make_entry(
        "显式同名感官互斥书",
        2,
        "五感描写引擎：轻嗅微距流",
        &["丝袜", "足尖", "轻嗅"],
        "【五感描写引擎·轻嗅微距流】凑近轻嗅丝袜与足尖微距触碰时的细腻写实描写「EXPLICIT_SAME_NAME_MOD_2」。",
        false,
    );
    mod_a.inclusion_group = "skill:sensory_craft".to_string();

    let mut mod_b = make_entry(
        "显式同名感官互斥书",
        3,
        "五感描写引擎：浓烈渲染流",
        &["丝袜", "足尖", "轻嗅"],
        "【五感描写引擎·浓烈渲染流】凑近轻嗅丝袜与足尖触碰时的浓烈情绪渲染风格「EXPLICIT_SAME_NAME_MOD_3」。",
        false,
    );
    mod_b.inclusion_group = "skill:sensory_craft".to_string();

    wi_repo
        .put_book(
            "显式同名感官互斥书",
            1,
            vec![charter_entry, mod_a, mod_b],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    service
        .compile_books(
            &["显式同名感官互斥书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile succeeds");

    let units = compiler_repo
        .list_compiled_units(&["显式同名感官互斥书".to_string()])
        .await
        .unwrap();
    let mod_a_id = units
        .iter()
        .find(|u| u.uid == 2)
        .expect("uid 2 compiled")
        .unit_id
        .clone();
    let mod_b_id = units
        .iter()
        .find(|u| u.uid == 3)
        .expect("uid 3 compiled")
        .unit_id
        .clone();
    assert!(
        units
            .iter()
            .all(|u| u.exclusive_group == "skill:sensory_craft"),
        "all three entries must carry explicit inclusion_group = skill:sensory_craft: {units:?}"
    );

    // 1. LLM Reconstructor selects both same-book entries explicitly carrying
    //    `entry.inclusion_group = "skill:sensory_craft"`: strict entry-level exclusivity MUST drop
    //    the second entry AND the co-admitted charter (NO book-level relaxation!).
    let mod_a_c = mod_a_id.clone();
    let mod_b_c = mod_b_id.clone();
    let greedy_llm = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [mod_a_c, mod_b_c],
                "rejected_false_positives": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 45,
        })
    });

    let llm_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "显式同名感官互斥书".to_string())],
                user_input: "她赤足踩在木地板上，凑近轻嗅丝袜与足尖微距触碰。".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&greedy_llm),
        )
        .await
        .expect("llm explicit skill:sensory_craft plan succeeds");

    assert_eq!(
        llm_res.brief.included_unit_ids,
        vec![mod_a_id.clone()],
        "explicit entry.inclusion_group = `skill:sensory_craft` must strictly enforce entry-level exclusivity (no book-level relaxation): {:?}",
        llm_res.brief.included_unit_ids
    );
    assert!(
        llm_res.brief.text.contains("EXPLICIT_SAME_NAME_MOD_2")
            && !llm_res.brief.text.contains("EXPLICIT_SAME_NAME_MOD_3")
            && !llm_res.brief.text.contains("EXPLICIT_SAME_NAME_CHARTER_1"),
        "LLM <scene_brief> must include only mod_a under explicit skill:sensory_craft: {}",
        llm_res.brief.text
    );
    assert!(
        llm_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("exclusive_group_enforced") && d.contains("skill:sensory_craft")),
        "dropping conflicting same-book entries under explicit skill:sensory_craft must be logged: {:?}",
        llm_res.trace.diagnostics
    );

    // 2. Pure-local mode must also enforce strict entry-level exclusivity (at most 1 entry admitted).
    let local_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "显式同名感官互斥书".to_string())],
                user_input: "她赤足踩在木地板上，凑近轻嗅丝袜与足尖微距触碰。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("local explicit skill:sensory_craft plan succeeds");

    assert_eq!(
        local_res.brief.included_unit_ids.len(),
        1,
        "pure-local mode must also enforce strict entry-level exclusivity when entry.inclusion_group = `skill:sensory_craft`: {:?}",
        local_res.brief.included_unit_ids
    );
    assert!(
        local_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("exclusive_group_enforced") && d.contains("skill:sensory_craft")),
        "pure-local mode must log exclusive_group_enforced for explicit skill:sensory_craft: {:?}",
        local_res.trace.diagnostics
    );
}

#[tokio::test]
async fn planner_v4_multiturn_continuation_preserves_sensual_intent_global_play_and_character() {
    use super::planner::{
        TurnContinuityMode, build_query_signals, detect_turn_continuity_mode,
        detect_turn_sensual_intent,
    };

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let nsfw_charter = make_entry(
        "人外nsfw",
        1,
        "人外感官引擎 · 核心总纲",
        &[],
        "【核心总纲】五感触觉与人外调教描写需兼顾体温湿度与节奏递进「CONT_CHARTER_1」。",
        true,
    );
    let tentacle_play = make_entry(
        "人外nsfw",
        10,
        "半透明触手调教模块",
        &["触手，乳头"],
        "【触手调教模块】半透明触手群缠绕脚踝与腰际时的温热湿滑感官调教细描「CONT_TENTACLE_10」。",
        false,
    );
    let amiya = make_entry(
        "明日方舟角色书",
        5,
        "阿米娅",
        &["阿米娅"],
        "阿米娅是罗德岛公开领袖，源石技艺出众，性格温柔坚定「CONT_AMIYA_5」。",
        false,
    );
    let glove_charter = make_entry(
        "手套世界书",
        1,
        "手套描写引擎 · 核心总纲",
        &[],
        "【核心总纲】五感织物与手套贴合纹理描写总纲「CONT_GLOVE_CHARTER_1」。",
        true,
    );
    let half_finger_glove = make_entry(
        "手套世界书",
        3,
        "半指手套",
        &["半指手套"],
        "【五感描写引擎·半指手套】皮革半指手套的指节弧度与缝线细节描写「CONT_GLOVE_HALF_3」。",
        false,
    );

    wi_repo
        .put_book("人外nsfw", 1, vec![nsfw_charter, tentacle_play])
        .await;
    wi_repo.put_book("明日方舟角色书", 1, vec![amiya]).await;
    wi_repo
        .put_book("手套世界书", 1, vec![glove_charter, half_finger_glove])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // 1. Zero-keyword sensual follow-up preserves sensual intent, global play module + charter,
    //    and active character via TurnContinuityMode::Continuation.
    let cont_req = PlannedWorldContextRequest {
        scoped_books: vec![
            (WorldBookScope::Character, "明日方舟角色书".to_string()),
            (WorldBookScope::Global, "人外nsfw".to_string()),
        ],
        chat_history: vec![
            (
                "user".to_string(),
                "半透明触手群缠住阿米娅的脚踝，开启感官调教试炼。".to_string(),
            ),
            (
                "assistant".to_string(),
                "半透明触手顺着阿米娅的脚踝缓缓攀附，微凉的湿滑质感沿着小腿蔓延。".to_string(),
            ),
        ],
        user_input: "继续，别停，再展开写细一点".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };

    assert_eq!(
        detect_turn_continuity_mode(&cont_req),
        TurnContinuityMode::Continuation
    );
    let cont_signals = build_query_signals(&cont_req);
    assert!(detect_turn_sensual_intent(&cont_req, &cont_signals));
    assert!(
        cont_signals
            .fts_terms
            .iter()
            .any(|t| t.contains("阿米娅") || t.contains("触手")),
        "Continuation mode must enrich FTS terms from prior user/assistant turns: {:?}",
        cont_signals.fts_terms
    );

    let cont_res = service
        .plan_world_context(&cont_req, None)
        .await
        .expect("continuation plan succeeds");

    assert!(
        cont_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("人外nsfw#10#")),
        "Continuation must keep active global play module: {:?}",
        cont_res.brief.included_unit_ids
    );
    assert!(
        cont_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("人外nsfw#1#")),
        "Continuation must co-admit same-book sensory charter: {:?}",
        cont_res.brief.included_unit_ids
    );
    assert!(
        cont_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("明日方舟角色书#5#")),
        "Continuation must preserve active character across zero-keyword follow-up: {:?}",
        cont_res.brief.included_unit_ids
    );
    assert!(
        cont_res.brief.text.contains("CONT_TENTACLE_10")
            && cont_res.brief.text.contains("CONT_CHARTER_1")
            && cont_res.brief.text.contains("CONT_AMIYA_5"),
        "Continuation <scene_brief> must include play module, charter, and character: {}",
        cont_res.brief.text
    );

    // 2. Elliptical SFW continuation preserves Turn 1 direct specific craft invocation
    //    (`半指手套` -> `user_or_cont_keys`) and co-admits its same-book `#1 核心` charter.
    let sfw_cont_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "手套世界书".to_string())],
        chat_history: vec![
            (
                "user".to_string(),
                "她戴着那双黑色半指手套帮我整理会议档案。".to_string(),
            ),
            (
                "assistant".to_string(),
                "黑色皮革半指手套的扣带在灯光下泛着柔和光泽。".to_string(),
            ),
        ],
        user_input: "继续，再细写这双".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };
    let sfw_cont_signals = build_query_signals(&sfw_cont_req);
    assert_eq!(sfw_cont_signals.turn_mode, TurnContinuityMode::Continuation);
    assert!(!detect_turn_sensual_intent(&sfw_cont_req, &sfw_cont_signals));

    let sfw_cont_res = service
        .plan_world_context(&sfw_cont_req, None)
        .await
        .expect("sfw continuation plan succeeds");
    assert!(
        sfw_cont_res.brief.text.contains("CONT_GLOVE_HALF_3")
            && sfw_cont_res.brief.text.contains("CONT_GLOVE_CHARTER_1"),
        "SFW continuation must keep specific craft invocation and charter active: {}",
        sfw_cont_res.brief.text
    );
}

#[tokio::test]
async fn planner_v4_multiturn_topic_pivot_clears_prior_sensual_toy_tentacle_with_zero_leaks() {
    use super::planner::{
        TurnContinuityMode, build_query_signals, detect_turn_continuity_mode,
        detect_turn_sensual_intent,
    };

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let nsfw_charter = make_entry(
        "人外nsfw",
        1,
        "人外感官引擎 · 核心总纲",
        &[],
        "【核心总纲】五感触觉与人外调教描写总纲「PIVOT_CHARTER_1」。",
        true,
    );
    let tentacle_play = make_entry(
        "人外nsfw",
        10,
        "触手调教模块",
        &["触手，乳头"],
        "【触手调教模块】半透明触手群缠绕感官调教「PIVOT_TENTACLE_10」。",
        false,
    );
    let toy_sensory = make_entry(
        "小玩具百科",
        20,
        "五感描写引擎：跳蛋震动",
        &["跳蛋", "震棒"],
        "【五感描写引擎·小玩具】跳蛋与震棒的微距震动描写「PIVOT_TOY_20」。",
        false,
    );
    let toy_device_fact = make_entry(
        "小玩具百科",
        21,
        "异体联动仪档案",
        &["异体联动仪"],
        "异体联动仪是一种古怪的实验装置，外壳带有编号与储能模块「PIVOT_DEVICE_21」。",
        false,
    );
    let amiya = make_entry(
        "罗德岛角色书",
        1,
        "阿米娅",
        &["阿米娅"],
        "阿米娅是罗德岛公开领袖，负责主持作战会议与后勤调度「PIVOT_AMIYA_1」。",
        false,
    );
    let silverash = make_entry(
        "罗德岛角色书",
        2,
        "银灰",
        &["银灰"],
        "银灰是喀兰贸易董事长，常年在谢拉格雪山庄园筹划商路「PIVOT_SILVERASH_2」。",
        false,
    );

    wi_repo
        .put_book("人外nsfw", 1, vec![nsfw_charter, tentacle_play])
        .await;
    wi_repo
        .put_book("小玩具百科", 1, vec![toy_sensory, toy_device_fact])
        .await;
    wi_repo
        .put_book("罗德岛角色书", 1, vec![amiya, silverash])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let scoped_books = vec![
        (WorldBookScope::Character, "罗德岛角色书".to_string()),
        (WorldBookScope::Global, "人外nsfw".to_string()),
        (WorldBookScope::Global, "小玩具百科".to_string()),
    ];

    let pivot_req = PlannedWorldContextRequest {
        scoped_books: scoped_books.clone(),
        chat_history: vec![
            (
                "user".to_string(),
                "半透明触手群与跳蛋和异体联动仪同时围住银灰，开启感官调教。".to_string(),
            ),
            (
                "assistant".to_string(),
                "跳蛋嗡鸣着贴紧银灰，触手与异体联动仪缓缓启动。".to_string(),
            ),
        ],
        user_input: "梦境彻底消散，她整理好衣着回到舰桥去会议室找阿米娅谈正事。".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };

    assert_eq!(
        detect_turn_continuity_mode(&pivot_req),
        TurnContinuityMode::TopicPivot
    );
    let pivot_signals = build_query_signals(&pivot_req);
    assert!(!detect_turn_sensual_intent(&pivot_req, &pivot_signals));

    let pivot_res = service
        .plan_world_context(&pivot_req, None)
        .await
        .expect("topic pivot plan succeeds");

    assert!(
        pivot_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("罗德岛角色书#1#")),
        "TopicPivot must admit freshly named character 阿米娅: {:?}",
        pivot_res.brief.included_unit_ids
    );
    assert!(
        !pivot_res.brief.included_unit_ids.iter().any(|id| {
            id.starts_with("人外nsfw#")
                || id.starts_with("小玩具百科#")
                || id.starts_with("罗德岛角色书#2#")
        }),
        "TopicPivot must block all prior sensual/toy/tentacle/history-only entries: {:?}",
        pivot_res.brief.included_unit_ids
    );
    assert!(
        pivot_res.brief.text.contains("PIVOT_AMIYA_1")
            && !pivot_res.brief.text.contains("PIVOT_CHARTER_1")
            && !pivot_res.brief.text.contains("PIVOT_TENTACLE_10")
            && !pivot_res.brief.text.contains("PIVOT_TOY_20")
            && !pivot_res.brief.text.contains("PIVOT_DEVICE_21")
            && !pivot_res.brief.text.contains("PIVOT_SILVERASH_2"),
        "TopicPivot <scene_brief> must contain zero leaks from discarded scene: {}",
        pivot_res.brief.text
    );

    // Turn 3 continuation after Turn 2 TopicPivot must NOT resurrect Turn 1 sensual intent.
    let post_pivot_cont_req = PlannedWorldContextRequest {
        scoped_books,
        chat_history: vec![
            (
                "user".to_string(),
                "半透明触手群与跳蛋和异体联动仪同时围住银灰，开启感官调教。".to_string(),
            ),
            (
                "assistant".to_string(),
                "跳蛋嗡鸣着贴紧银灰，触手与异体联动仪缓缓启动。".to_string(),
            ),
            (
                "user".to_string(),
                "梦境彻底消散，她整理好衣着回到舰桥去会议室找阿米娅谈正事。".to_string(),
            ),
            (
                "assistant".to_string(),
                "阿米娅在会议室摊开补给清单，等待汇报。".to_string(),
            ),
        ],
        user_input: "继续，详细说说".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };
    let post_pivot_signals = build_query_signals(&post_pivot_cont_req);
    assert_eq!(
        post_pivot_signals.turn_mode,
        TurnContinuityMode::Continuation
    );
    assert!(
        !detect_turn_sensual_intent(&post_pivot_cont_req, &post_pivot_signals),
        "Turn 3 continuation after a TopicPivot must not resurrect pre-pivot sensual intent"
    );
    let post_pivot_res = service
        .plan_world_context(&post_pivot_cont_req, None)
        .await
        .expect("post-pivot continuation plan succeeds");
    assert!(
        post_pivot_res.brief.text.contains("PIVOT_AMIYA_1")
            && !post_pivot_res.brief.text.contains("PIVOT_TENTACLE_10")
            && !post_pivot_res.brief.text.contains("PIVOT_TOY_20")
            && !post_pivot_res.brief.text.contains("PIVOT_DEVICE_21"),
        "Turn 3 continuation after TopicPivot must stay on 阿米娅 with zero pre-pivot leaks: {}",
        post_pivot_res.brief.text
    );
}

#[tokio::test]
async fn planner_v4_direct_sfw_specific_craft_co_admits_charter_while_suppressing_mundane_keys() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let glove_charter = make_entry(
        "手套世界书",
        1,
        "核心/手套描写引擎",
        &[],
        "【五感描写引擎·手套核心总纲】描写手套时注重皮革纹理、指节弯折褶皱与织物贴合感「SFW_GLOVE_CHARTER_1」。",
        true,
    );
    let mundane_sensory = make_entry(
        "手套世界书",
        2,
        "五感描写引擎：日常手套与鞋履",
        &["手套", "机械", "鞋子", "运动鞋", "帆布鞋"],
        "【五感描写引擎·日常杂项】围绕普通手套、机械与鞋子展开的感官描写「SFW_MUNDANE_LEAK_2」。",
        false,
    );
    let half_finger_glove = make_entry(
        "手套世界书",
        3,
        "五感描写引擎：半指手套",
        &["半指手套"],
        "【五感描写引擎·半指手套】重点刻画半指手套露出的指节线条、腕口按扣与掌心防滑车线「SFW_HALF_FINGER_3」。",
        false,
    );

    wi_repo
        .put_book(
            "手套世界书",
            1,
            vec![glove_charter.clone(), mundane_sensory.clone(), half_finger_glove.clone()],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
    let books = vec![(WorldBookScope::Global, "手套世界书".to_string())];

    // 1. Direct SFW specific >=3-char craft invocation (`半指手套`) activates `#3` AND
    //    co-admits `#1 核心/手套描写引擎` even on a pure SFW turn!
    let specific_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: books.clone(),
                user_input: "她戴着一双黑色半指手套，在办公室安静地翻阅会议记录。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("direct specific SFW craft plan succeeds");

    assert!(
        specific_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("手套世界书#3#")),
        "Direct SFW specific craft `半指手套` must activate `#3`: {:?}",
        specific_res.brief.included_unit_ids
    );
    assert!(
        specific_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("手套世界书#1#")),
        "Direct SFW specific craft `半指手套` must co-admit `#1 核心/手套描写引擎`: {:?}",
        specific_res.brief.included_unit_ids
    );
    assert!(
        !specific_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("手套世界书#2#")),
        "Mundane sensory entry `#2` must stay suppressed: {:?}",
        specific_res.brief.included_unit_ids
    );
    assert!(
        specific_res.brief.text.contains("SFW_HALF_FINGER_3")
            && specific_res.brief.text.contains("SFW_GLOVE_CHARTER_1")
            && !specific_res.brief.text.contains("SFW_MUNDANE_LEAK_2"),
        "<scene_brief> must include `#3` + `#1` and exclude `#2`: {}",
        specific_res.brief.text
    );

    // 2. Mundane everyday keys (`手套`, `机械`, `鞋子`, `运动鞋`, `帆布鞋`) stay 100% suppressed!
    for mundane_prompt in [
        "她摘下普通手套放到桌上，继续整理档案。",
        "工程师正在检修这台老旧的机械设备。",
        "我换好运动鞋和鞋子，准备出门去买帆布鞋。",
    ] {
        let mundane_res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: books.clone(),
                    user_input: mundane_prompt.to_string(),
                    use_llm_reconstructor: false,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("mundane prompt plan succeeds");
        assert!(
            mundane_res.brief.included_unit_ids.is_empty(),
            "Mundane SFW prompt `{mundane_prompt}` must have 0 sensory leaks: {:?}",
            mundane_res.brief.included_unit_ids
        );
    }

    // 3. Large-corpus (>250 units) coarse prefilter bypass: 260 noisy sensory entries whose
    //    text matches `办公室安静翻阅会议记录` fill FTS `COARSE_MAX_SENSORY_UNITS_ORDINARY=4`
    //    first, yet `手套世界书#3 半指手套` bypasses the ordinary cap in step (a) and hydrates `#1`!
    let mut noisy_entries = Vec::<WorldEntry>::with_capacity(260);
    for idx in 1..=260_i64 {
        noisy_entries.push(make_entry(
            "感官噪声大书",
            idx,
            &format!("五感描写引擎·噪声#{idx}"),
            &["鞋子", "手套"],
            &format!(
                "【五感描写引擎·噪声#{idx}】办公室安静翻阅会议记录时的呼吸与微距氛围 NOISY_SENSORY_{idx}。"
            ),
            false,
        ));
    }
    wi_repo.put_book("感官噪声大书", 1, noisy_entries).await;

    let large_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![
                    (WorldBookScope::Global, "感官噪声大书".to_string()),
                    (WorldBookScope::Global, "手套世界书".to_string()),
                ],
                user_input: "她戴着一双黑色半指手套，在办公室安静地翻阅会议记录。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("large-corpus direct SFW specific craft plan succeeds");

    assert!(
        large_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("手套世界书#3#"))
            && large_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("手套世界书#1#")),
        "Direct SFW specific craft must bypass ordinary coarse sensory cap and hydrate charter: {:?}",
        large_res.brief.included_unit_ids
    );
    assert!(
        !large_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("感官噪声大书#")),
        "Zero noisy sensory entries may leak on large corpus: {:?}",
        large_res.brief.included_unit_ids
    );
}

#[tokio::test]
async fn planner_v4_character_non_core_facet_co_pairs_core_and_respects_exclusive_group() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let silverash_core = "银灰是喀兰贸易董事长，冷静深沉，习惯以大局谋划谢拉格的未来「CHAR_SA_CORE」。";
    let silverash_abilities =
        "【战斗技能】真银斩：挥舞手杖剑释放大范围斩击并削弱敌方隐匿「CHAR_SA_ABILITIES」。";
    let silverash_full = format!("{silverash_core}\n\n{silverash_abilities}");
    let sa_entry = make_entry("方舟人物", 10, "银灰", &["银灰"], &silverash_full, false);
    let sa_core_start = silverash_full.find(silverash_core).unwrap();
    let sa_core_end = sa_core_start + silverash_core.len();
    let sa_ab_start = silverash_full.find(silverash_abilities).unwrap();
    let sa_ab_end = sa_ab_start + silverash_abilities.len();

    let mut bundles = vec![CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "方舟人物".to_string(),
            uid: 10,
            content_sha256: sa_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: silverash_core.to_string(),
            disambiguation_hints: vec!["喀兰贸易".to_string(), "谢拉格".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "方舟人物#10#u00:core".to_string(),
                book_name: "方舟人物".to_string(),
                uid: 10,
                content_sha256: sa_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "character_profile".to_string(),
                exclusive_group: String::new(),
                title: "银灰 · 核心档案".to_string(),
                compact_text: silverash_core.to_string(),
                activation_condition: "提及银灰时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["银灰".to_string()],
                byte_start: sa_core_start,
                byte_end: sa_core_end,
                token_count: estimate_tokens_fast(silverash_core),
            },
            CompiledUnit {
                unit_id: "方舟人物#10#u01:abilities".to_string(),
                book_name: "方舟人物".to_string(),
                uid: 10,
                content_sha256: sa_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "abilities".to_string(),
                domain_slot: "entity:abilities".to_string(),
                exclusive_group: String::new(),
                title: "银灰 · 战斗技能".to_string(),
                compact_text: silverash_abilities.to_string(),
                activation_condition: "讨论真银斩或战斗技能时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["真银斩".to_string()],
                byte_start: sa_ab_start,
                byte_end: sa_ab_end,
                token_count: estimate_tokens_fast(silverash_abilities),
            },
        ],
        triples: Vec::new(),
    }];

    // Two characters sharing an explicit `exclusive_group` on their `core` identity cards:
    // Character A (`uid = 20`) claims `party:vanguard_leader`; Character B (`uid = 21`) has
    // `u01:abilities` selected without conflict, while its `u00:core` conflicts on the group.
    let vanguard_a_core = "德克萨斯是企鹅物流先锋干员，沉默干练「CHAR_TEX_CORE」。";
    let vanguard_a_entry = make_entry("方舟人物", 20, "德克萨斯", &["德克萨斯"], vanguard_a_core, false);
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "方舟人物".to_string(),
            uid: 20,
            content_sha256: vanguard_a_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: vanguard_a_core.to_string(),
            disambiguation_hints: vec!["企鹅物流".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "方舟人物#20#u00:core".to_string(),
            book_name: "方舟人物".to_string(),
            uid: 20,
            content_sha256: vanguard_a_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "character_profile".to_string(),
            exclusive_group: "party:vanguard_leader".to_string(),
            title: "德克萨斯 · 核心档案".to_string(),
            compact_text: vanguard_a_core.to_string(),
            activation_condition: "提及德克萨斯时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["德克萨斯".to_string()],
            byte_start: 0,
            byte_end: vanguard_a_core.len(),
            token_count: estimate_tokens_fast(vanguard_a_core),
        }],
        triples: Vec::new(),
    });

    let vanguard_b_core = "推进之王是维多利亚格拉斯哥帮首领，冷静沉稳「CHAR_SIEGE_CORE」。";
    let vanguard_b_abilities = "【战斗技能】跃空锤：跃起以战锤重击前方敌人「CHAR_SIEGE_ABILITIES」。";
    let vanguard_b_full = format!("{vanguard_b_core}\n\n{vanguard_b_abilities}");
    let vanguard_b_entry =
        make_entry("方舟人物", 21, "推进之王", &["推进之王"], &vanguard_b_full, false);
    let vb_core_start = vanguard_b_full.find(vanguard_b_core).unwrap();
    let vb_core_end = vb_core_start + vanguard_b_core.len();
    let vb_ab_start = vanguard_b_full.find(vanguard_b_abilities).unwrap();
    let vb_ab_end = vb_ab_start + vanguard_b_abilities.len();
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "方舟人物".to_string(),
            uid: 21,
            content_sha256: vanguard_b_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: vanguard_b_core.to_string(),
            disambiguation_hints: vec!["格拉斯哥帮".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: "方舟人物#21#u00:core".to_string(),
                book_name: "方舟人物".to_string(),
                uid: 21,
                content_sha256: vanguard_b_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "character_profile".to_string(),
                exclusive_group: "party:vanguard_leader".to_string(),
                title: "推进之王 · 核心档案".to_string(),
                compact_text: vanguard_b_core.to_string(),
                activation_condition: "提及推进之王时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["推进之王".to_string()],
                byte_start: vb_core_start,
                byte_end: vb_core_end,
                token_count: estimate_tokens_fast(vanguard_b_core),
            },
            CompiledUnit {
                unit_id: "方舟人物#21#u01:abilities".to_string(),
                book_name: "方舟人物".to_string(),
                uid: 21,
                content_sha256: vanguard_b_entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "abilities".to_string(),
                domain_slot: "entity:abilities".to_string(),
                exclusive_group: String::new(),
                title: "推进之王 · 战斗技能".to_string(),
                compact_text: vanguard_b_abilities.to_string(),
                activation_condition: "提及跃空锤时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["跃空锤".to_string()],
                byte_start: vb_ab_start,
                byte_end: vb_ab_end,
                token_count: estimate_tokens_fast(vanguard_b_abilities),
            },
        ],
        triples: Vec::new(),
    });

    let manifest = CompiledBookManifest {
        book_name: "方舟人物".to_string(),
        book_revision: 1,
        book_role: "character_roster".to_string(),
        domain_summary: "角色能力与核心档案测试书".to_string(),
        skill_slots: Vec::new(),
        entity_count: 3,
        compiled_entry_count: 3,
        updated_at_ms: 1_700_000_000_000,
    };
    wi_repo
        .put_book(
            "方舟人物",
            1,
            vec![sa_entry, vanguard_a_entry, vanguard_b_entry],
        )
        .await;
    compiler_repo
        .upsert_compiled_book_bundles(bundles, Some(manifest))
        .await
        .expect("seed compiled character bundles succeeds");

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // 1. LLM selects ONLY `u01:abilities`: step (b.3) MUST co-pair `u00:core` right before it.
    let abilities_only_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_characters": ["方舟人物#10#u01:abilities"],
                "rejected_false_positives": []
            })
            .to_string(),
            prompt_tokens: 160,
            completion_tokens: 35,
        })
    });

    let co_pair_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "方舟人物".to_string())],
                user_input: "请描述真银斩出手时的战术威势。".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&abilities_only_llm),
        )
        .await
        .expect("character core co-pairing succeeds");

    let core_pos = co_pair_res
        .brief
        .included_unit_ids
        .iter()
        .position(|id| id == "方舟人物#10#u00:core")
        .expect("u00:core must be co-paired alongside u01:abilities");
    let abilities_pos = co_pair_res
        .brief
        .included_unit_ids
        .iter()
        .position(|id| id == "方舟人物#10#u01:abilities")
        .expect("u01:abilities must remain included");
    assert!(
        core_pos < abilities_pos,
        "co-paired u00:core must appear before u01:abilities: {:?}",
        co_pair_res.brief.included_unit_ids
    );
    assert!(
        co_pair_res.brief.text.contains("CHAR_SA_CORE")
            && co_pair_res.brief.text.contains("CHAR_SA_ABILITIES"),
        "<scene_brief> must include both core card and abilities: {}",
        co_pair_res.brief.text
    );

    // 2. When another character already claimed `party:vanguard_leader`, co-paired `#21#u00:core`
    //    must still be dropped by step (d) `exclusive_group` enforcement!
    let conflicting_group_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_characters": [
                    "方舟人物#20#u00:core",
                    "方舟人物#21#u01:abilities"
                ],
                "rejected_false_positives": []
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 45,
        })
    });

    let conflict_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "方舟人物".to_string())],
                user_input: "德克萨斯先手切入，旁边有人使出跃空锤配合。".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&conflicting_group_llm),
        )
        .await
        .expect("exclusive_group enforcement after core co-pairing succeeds");

    assert!(
        conflict_res
            .brief
            .included_unit_ids
            .contains(&"方舟人物#20#u00:core".to_string()),
        "winning vanguard core #20#u00:core must be kept: {:?}",
        conflict_res.brief.included_unit_ids
    );
    assert!(
        !conflict_res
            .brief
            .included_unit_ids
            .contains(&"方舟人物#21#u00:core".to_string()),
        "conflicting co-paired #21#u00:core must be dropped by exclusive_group: {:?}",
        conflict_res.brief.included_unit_ids
    );
    assert!(
        conflict_res.trace.diagnostics.iter().any(|d| {
            d.contains("exclusive_group_enforced") && d.contains("party:vanguard_leader")
        }),
        "dropping conflicting co-paired core must be logged: {:?}",
        conflict_res.trace.diagnostics
    );
}

#[tokio::test]
async fn planner_v4_splits_chinese_comma_compound_world_keys_during_matching() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let entry_compound = make_entry(
        "复合键测试书",
        1,
        "异种感官模块",
        &["触手，乳头", "/foo，bar/i"],
        "【五感描写引擎·触手】半透明触手与敏感触觉描写「COMPOUND_TENTACLE_1」。",
        false,
    );
    let entry_multi_sep = make_entry(
        "复合键测试书",
        2,
        "束缚玩法模块",
        &["束缚、拷问；羞辱"],
        "【五感描写引擎·束缚】捆绑束缚与拷问节奏描写「COMPOUND_BONDAGE_2」。",
        false,
    );
    wi_repo
        .put_book(
            "复合键测试书",
            1,
            vec![entry_compound, entry_multi_sep],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let books = vec![(WorldBookScope::Global, "复合键测试书".to_string())];

    // 1. User mentions ONLY `触手` (first segment of `"触手，乳头"`).
    let res_first = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: books.clone(),
                user_input: "半透明的触手从阴影里缓缓伸出。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("first compound sub-key plan succeeds");
    assert!(
        res_first
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("复合键测试书#1#"))
            && res_first.brief.text.contains("COMPOUND_TENTACLE_1"),
        "Splitting `触手，乳头` must match standalone `触手`: {:?}",
        res_first.brief.included_unit_ids
    );

    // 2. User mentions ONLY `乳头` (second segment of `"触手，乳头"`).
    let res_second = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: books.clone(),
                user_input: "微凉的指尖轻轻擦过乳头。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("second compound sub-key plan succeeds");
    assert!(
        res_second
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("复合键测试书#1#"))
            && res_second.brief.text.contains("COMPOUND_TENTACLE_1"),
        "Splitting `触手，乳头` must match standalone `乳头`: {:?}",
        res_second.brief.included_unit_ids
    );

    // 3. User mentions ONLY `拷问` (middle segment of `"束缚、拷问；羞辱"`).
    let res_third = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: books,
                user_input: "地牢里的拷问仪式刚刚拉开序幕。".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("multi-separator compound sub-key plan succeeds");
    assert!(
        res_third
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("复合键测试书#2#"))
            && res_third.brief.text.contains("COMPOUND_BONDAGE_2"),
        "Splitting `束缚、拷问；羞辱` must match standalone `拷问`: {:?}",
        res_third.brief.included_unit_ids
    );
}

#[tokio::test]
async fn planner_v4_coarse_prefilter_exact_key_sensory_never_starved_by_fts_sensory_flood() {
    use super::planner::build_query_signals;

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Build a >250-unit large corpus so `use_coarse_prefilter` activates:
    // 45 unrelated sensory entries repeat the descriptive query words so they dominate FTS
    // ranks #1..#45 (> both old cap 24 and new cap 36), plus 215 extra sensory entries.
    let mut flood_entries = Vec::<WorldEntry>::with_capacity(260);
    for idx in 1..=260_i64 {
        let content = if idx <= 45 {
            format!(
                "【五感描写引擎·泛用感官噪声#{idx}】微距特写、温度湿度、呼吸节奏、光影层次、肌肤触感、感官调教氛围 FLOOD_NOISE_{idx}。"
            )
        } else {
            format!("【五感描写引擎·背景感官条目#{idx}】常规感官节奏与气味铺垫 BG_SENSORY_{idx}。")
        };
        flood_entries.push(make_entry(
            "感官大百科",
            idx,
            &format!("五感描写引擎·噪声条目#{idx}"),
            &[],
            &content,
            false,
        ));
    }

    let helmet_charter = make_entry(
        "_极品调教",
        1,
        "极品调教 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】调教装置感官反馈与节奏递进总纲「EXACT_HELMET_CHARTER_1」。",
        true,
    );
    let vr_helmet = make_entry(
        "_极品调教",
        977,
        "VR洗脑电击联动头盔",
        &["VR洗脑电击联动头盔"],
        "【五感描写引擎·VR洗脑电击联动头盔】头戴式VR洗脑电击联动头盔触发微电流脉冲与视觉催眠联动「EXACT_VR_HELMET_977」。",
        false,
    );

    let shoe_charter = make_entry(
        "我的色色整理",
        1,
        "色色整理 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】私密织物与体液细节描写总纲「EXACT_SHOE_CHARTER_1」。",
        true,
    );
    let shoe_play = make_entry(
        "我的色色整理",
        3,
        "射鞋",
        &["射到", "鞋交"],
        "【五感描写引擎·射鞋】鞋交与射到内衬鞋垫时的温热湿滑与织物渗透描写「EXACT_SHOE_PLAY_3」。",
        false,
    );

    wi_repo.put_book("感官大百科", 1, flood_entries).await;
    wi_repo
        .put_book("_极品调教", 1, vec![helmet_charter, vr_helmet])
        .await;
    wi_repo
        .put_book("我的色色整理", 1, vec![shoe_charter, shoe_play])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    let books = vec![
        (WorldBookScope::Global, "感官大百科".to_string()),
        (WorldBookScope::Global, "_极品调教".to_string()),
        (WorldBookScope::Global, "我的色色整理".to_string()),
    ];

    // 1. Explicit ExactKey sensory winner `_极品调教#977` (`VR洗脑电击联动头盔`) behind 45
    //    higher-ranked FTS sensory flood hits MUST never be starved.
    let helmet_req = PlannedWorldContextRequest {
        scoped_books: books.clone(),
        user_input: "开启感官调教，用微距特写细描温度湿度、呼吸节奏、光影层次与肌肤触感，给她戴上VR洗脑电击联动头盔。"
            .to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };

    let helmet_res = service
        .plan_world_context(&helmet_req, None)
        .await
        .expect("vr helmet sensual plan succeeds");

    // Verify the test genuinely generated >= 40 noisy FTS hits ahead of the ExactKey target.
    let helmet_sig = build_query_signals(&helmet_req);
    let book_names: Vec<String> = books.iter().map(|(_, b)| b.clone()).collect();
    let fts_hits = compiler_repo
        .search_units_fts(&helmet_sig.fts_query, &book_names, 60)
        .await
        .expect("fts search succeeds");
    let flood_before_target = fts_hits
        .iter()
        .take_while(|h| !h.unit.unit_id.starts_with("_极品调教#977#"))
        .filter(|h| h.unit.book_name == "感官大百科")
        .count();
    assert!(
        flood_before_target >= 40,
        "test setup must place >= 40 unrelated FTS sensory hits ahead of ExactKey target, got {flood_before_target}"
    );

    assert!(
        helmet_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("_极品调教#977#")),
        "ExactKey sensory entry `_极品调教#977` must never be starved behind 40+ FTS hits: {:?}",
        helmet_res.brief.included_unit_ids
    );
    assert!(
        helmet_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("_极品调教#1#")),
        "Winning ExactKey sensory entry must co-admit its same-book charter: {:?}",
        helmet_res.brief.included_unit_ids
    );
    assert!(
        helmet_res.brief.text.contains("EXACT_VR_HELMET_977")
            && helmet_res.brief.text.contains("EXACT_HELMET_CHARTER_1")
            && !helmet_res.brief.text.contains("FLOOD_NOISE_"),
        "<scene_brief> must render `_极品调教#977` + charter without noisy sensory flood: {}",
        helmet_res.brief.text
    );

    // 2. Explicit 2-char ExactKey sensory winner `我的色色整理#3` (`射鞋`, keys `射到`/`鞋交`)
    //    behind the same 45 FTS sensory flood hits MUST also never be starved.
    let shoe_req = PlannedWorldContextRequest {
        scoped_books: books,
        user_input: "继续开启感官调教，用微距特写细描温度湿度、呼吸节奏、光影层次与肌肤触感，最后在鞋交后射到内衬里。"
            .to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };

    let shoe_res = service
        .plan_world_context(&shoe_req, None)
        .await
        .expect("shoe play sensual plan succeeds");
    assert!(
        shoe_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("我的色色整理#3#")),
        "ExactKey sensory entry `我的色色整理#3` (`射鞋`) must never be starved behind 40+ FTS hits: {:?}",
        shoe_res.brief.included_unit_ids
    );
    assert!(
        shoe_res.brief.text.contains("EXACT_SHOE_PLAY_3")
            && shoe_res.brief.text.contains("EXACT_SHOE_CHARTER_1")
            && !shoe_res.brief.text.contains("FLOOD_NOISE_"),
        "<scene_brief> must render `我的色色整理#3` + charter without noisy sensory flood: {}",
        shoe_res.brief.text
    );
}

#[tokio::test]
async fn planner_v4_multiturn_continuation_long_generic_followup_enriches_fts_and_recalls_prior_topic()
{
    use super::planner::{
        TurnContinuityMode, build_query_signals, detect_turn_continuity_mode,
        detect_turn_sensual_intent,
    };

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Large (>250 units) corpus with 45 noisy sensory entries matching the generic follow-up words.
    let mut noise_entries = Vec::<WorldEntry>::with_capacity(250);
    for idx in 1..=250_i64 {
        let content = if idx <= 45 {
            format!(
                "【五感描写引擎·泛用细节噪声#{idx}】细腻刻画脚边织物与气息的细节，以及此刻的神情和反应 CONT_NOISE_{idx}。"
            )
        } else {
            format!("【五感描写引擎·占位条目#{idx}】无关感官背景条目 CONT_BG_{idx}。")
        };
        noise_entries.push(make_entry(
            "感官干扰大书",
            idx,
            &format!("五感描写引擎·干扰#{idx}"),
            &[],
            &content,
            false,
        ));
    }

    let footwear_charter = make_entry(
        "鞋袜感官引擎",
        1,
        "鞋袜感官引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】描写鞋履织物、袜底湿度与鞋腔气息的递进法则「CONT_LONG_CHARTER_1」。",
        true,
    );
    let moccasin_play = make_entry(
        "鞋袜感官引擎",
        12,
        "鹿皮莫卡辛与真丝袜",
        &["鹿皮莫卡辛", "真丝袜"],
        "【五感描写引擎·鹿皮莫卡辛与真丝袜】细描鹿皮莫卡辛鞋腔内衬与透肤真丝袜袜底贴合时的微暖湿度与细腻织物纹理「CONT_LONG_MOCCASIN_12」。",
        false,
    );
    // Deliberately give `阿米娅` empty `keys` so on a >250-unit corpus she can ONLY enter the
    // coarse pool through FTS enrichment carrying `last_user`'s topic terms!
    let amiya_zero_key = make_entry(
        "明日方舟角色书",
        7,
        "阿米娅",
        &[],
        "阿米娅是罗德岛公开领袖，少女干员，性格温柔坚定，神情细腻敏感，耳尖容易泛红「CONT_LONG_AMIYA_7」。",
        false,
    );

    wi_repo.put_book("感官干扰大书", 1, noise_entries).await;
    wi_repo
        .put_book("鞋袜感官引擎", 1, vec![footwear_charter, moccasin_play])
        .await;
    wi_repo
        .put_book("明日方舟角色书", 1, vec![amiya_zero_key])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Long generic Continuation follow-up (>= 30 non-ws chars, >= 6 descriptive words, zero
    // entity/book keywords repeated — mirrors real-world `a_t4`).
    let followup = "继续，别停，再多细腻刻画一下刚才她脚边织物与气息的细节，以及她现在的神情和反应。";
    assert!(
        followup.chars().filter(|c| !c.is_whitespace()).count() >= 30,
        "follow-up sentence must be >= 30 non-whitespace chars"
    );

    let cont_req = PlannedWorldContextRequest {
        scoped_books: vec![
            (WorldBookScope::Character, "明日方舟角色书".to_string()),
            (WorldBookScope::Global, "感官干扰大书".to_string()),
            (WorldBookScope::Global, "鞋袜感官引擎".to_string()),
        ],
        chat_history: vec![
            (
                "user".to_string(),
                "阿米娅在桌边脱下鹿皮莫卡辛，露出穿着真丝袜的双足，我凑近轻嗅袜底与鞋腔里残留的温热气息。"
                    .to_string(),
            ),
            (
                "assistant".to_string(),
                "阿米娅耳尖微微泛红，脚上的鹿皮莫卡辛轻轻滑落，透肤真丝袜的袜底还带着体温。"
                    .to_string(),
            ),
        ],
        user_input: followup.to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };

    assert_eq!(
        detect_turn_continuity_mode(&cont_req),
        TurnContinuityMode::Continuation
    );
    let signals = build_query_signals(&cont_req);
    assert!(
        signals.fts_terms.len() <= 18,
        "Continuation FTS terms must stay within MAX_FTS_QUERY_TERMS (18): {:?}",
        signals.fts_terms
    );
    assert!(
        detect_turn_sensual_intent(&cont_req, &signals),
        "Long generic Continuation after sensual turn must preserve sensual intent"
    );
    for required_topic in ["鹿皮莫卡辛", "真丝袜", "阿米娅"] {
        assert!(
            signals
                .fts_terms
                .iter()
                .any(|t| t == required_topic || t.contains(required_topic)),
            "Long generic Continuation MUST still enrich fts_terms with last_user topic `{required_topic}`, got {:?}",
            signals.fts_terms
        );
    }
    assert!(
        signals
            .fts_terms
            .iter()
            .any(|t| t == "袜底" || t == "鞋腔" || t.contains("袜底") || t.contains("鞋腔")),
        "Long generic Continuation should carry prior 2-char garment/footwear terms (`袜底`/`鞋腔`), got {:?}",
        signals.fts_terms
    );

    let res = service
        .plan_world_context(&cont_req, None)
        .await
        .expect("long generic continuation plan succeeds");

    assert!(
        res.brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("鞋袜感官引擎#12#")),
        "Long generic Continuation must recall prior turn's global play book module: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("鞋袜感官引擎#1#")),
        "Long generic Continuation must co-admit same-book sensory charter: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("明日方舟角色书#7#")),
        "Long generic Continuation must recall prior turn's character via enriched FTS: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.brief.text.contains("CONT_LONG_MOCCASIN_12")
            && res.brief.text.contains("CONT_LONG_CHARTER_1")
            && res.brief.text.contains("CONT_LONG_AMIYA_7")
            && !res.brief.text.contains("CONT_NOISE_"),
        "Long generic Continuation <scene_brief> must include global play book + charter + character with zero noise leaks: {}",
        res.brief.text
    );
}

#[tokio::test]
async fn codex_v4_p1_01_mundane_under_desk_glove_never_triggers_sensory_gate() {
    use super::planner::{
        build_query_signals, detect_sensual_scene_intent, detect_turn_sensual_intent,
    };

    let mundane_prompt = "她弯腰捡起掉在桌下的手套。";
    assert!(
        !detect_sensual_scene_intent(&mundane_prompt.to_lowercase()),
        "everyday under-desk glove sentence must NOT trigger sensual intent"
    );
    assert!(
        detect_sensual_scene_intent("桌下调情") && detect_sensual_scene_intent("桌下隐秘"),
        "unambiguous adult under-desk compound cues must still trigger sensual intent"
    );

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let glove_charter = make_entry(
        "手套感官引擎",
        1,
        "手套描写引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】描写手套与私密织物贴合感官的总纲「CODEX_P101_CHARTER_1」。",
        true,
    );
    let glove_module = make_entry(
        "手套感官引擎",
        2,
        "五感描写引擎：手套触觉",
        &["手套", "桌下"],
        "【五感描写引擎·手套】手套指尖与掌心温度层次的感官特写「CODEX_P101_MODULE_2」。",
        false,
    );
    wi_repo
        .put_book("手套感官引擎", 1, vec![glove_charter, glove_module])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "手套感官引擎".to_string())],
        user_input: mundane_prompt.to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };

    let signals = build_query_signals(&req);
    assert!(
        !detect_turn_sensual_intent(&req, &signals),
        "turn sensual intent must be false for everyday under-desk glove prompt"
    );

    let res = service
        .plan_world_context(&req, None)
        .await
        .expect("mundane under-desk glove plan succeeds");

    assert!(
        res.brief.included_unit_ids.is_empty(),
        "everyday under-desk glove prompt must admit 0 sensory units (neither module nor charter): {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        !res.brief.text.contains("CODEX_P101_CHARTER_1")
            && !res.brief.text.contains("CODEX_P101_MODULE_2"),
        "<scene_brief> must leak zero sensory text on mundane under-desk glove prompt: {}",
        res.brief.text
    );
}

#[tokio::test]
async fn codex_v4_p1_02_topic_pivot_with_negated_sensual_word_blocks_current_and_next_continuation()
{
    use super::planner::{
        TurnContinuityMode, build_query_signals, detect_turn_continuity_mode,
        detect_turn_sensual_intent, strip_negated_dismissal_clauses,
    };

    assert_eq!(
        strip_negated_dismissal_clauses("不提刚才的触手，回到会议室谈正事。"),
        ("回到会议室谈正事".to_string(), true)
    );
    assert_eq!(
        strip_negated_dismissal_clauses("别提刚才的触手，告诉我今天天气"),
        ("告诉我今天天气".to_string(), true)
    );
    assert_eq!(
        strip_negated_dismissal_clauses("她弯腰捡起掉在桌下的手套。"),
        ("她弯腰捡起掉在桌下的手套。".to_string(), false)
    );

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let nsfw_charter = make_entry(
        "异种感官书",
        1,
        "异种感官引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】异种触手与感官装置的细腻触感总纲「CODEX_P102_CHARTER_1」。",
        true,
    );
    let tentacle_module = make_entry(
        "异种感官书",
        10,
        "五感描写引擎：螺纹触手",
        &["触手", "螺纹触手"],
        "【五感描写引擎·螺纹触手】半透明螺纹触手攀附与感官刺激描写「CODEX_P102_TENTACLE_10」。",
        false,
    );
    let device_module = make_entry(
        "异种感官书",
        11,
        "五感描写引擎：感官装置",
        &["感官装置"],
        "【五感描写引擎·感官装置】律动感官装置贴合与温热反馈描写「CODEX_P102_DEVICE_11」。",
        false,
    );
    let meeting_fact = make_entry(
        "罗德岛日常",
        5,
        "会议室简报规则",
        &["会议室"],
        "罗德岛会议室用于讨论作战部署、补给清单与日常正事汇报「CODEX_P102_MEETING_5」。",
        false,
    );

    wi_repo
        .put_book(
            "异种感官书",
            1,
            vec![nsfw_charter, tentacle_module, device_module],
        )
        .await;
    wi_repo
        .put_book("罗德岛日常", 1, vec![meeting_fact])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let scoped_books = vec![
        (WorldBookScope::Character, "罗德岛日常".to_string()),
        (WorldBookScope::Global, "异种感官书".to_string()),
    ];

    // Normal turn with a dismissed sensual clause must also stay non-sensual.
    let normal_negated_req = PlannedWorldContextRequest {
        scoped_books: scoped_books.clone(),
        user_input: "别提刚才的触手，告诉我今天天气".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };
    let normal_negated_sig = build_query_signals(&normal_negated_req);
    assert_eq!(normal_negated_sig.turn_mode, TurnContinuityMode::Normal);
    assert!(
        !detect_turn_sensual_intent(&normal_negated_req, &normal_negated_sig),
        "Normal turn with dismissed sensual clause must stay non-sensual"
    );
    assert!(
        !normal_negated_sig.user_lower.contains("触手"),
        "dismissed clause term must be stripped from Normal turn user_lower: {}",
        normal_negated_sig.user_lower
    );

    // Turn 2: TopicPivot containing a negated sensual keyword (`不提刚才的触手，回到会议室谈正事。`).
    let turn2_req = PlannedWorldContextRequest {
        scoped_books: scoped_books.clone(),
        chat_history: vec![
            (
                "user".to_string(),
                "描写螺纹触手和那个感官装置。".to_string(),
            ),
            (
                "assistant".to_string(),
                "半透明螺纹触手与感官装置缓缓启动。".to_string(),
            ),
        ],
        user_input: "不提刚才的触手，回到会议室谈正事。".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };

    assert_eq!(
        detect_turn_continuity_mode(&turn2_req),
        TurnContinuityMode::TopicPivot
    );
    let turn2_signals = build_query_signals(&turn2_req);
    assert!(
        !detect_turn_sensual_intent(&turn2_req, &turn2_signals),
        "TopicPivot mentioning a negated sensual word must NOT flip is_sensual_turn = true"
    );
    assert!(
        !turn2_signals.user_lower.contains("触手")
            && !turn2_signals.fts_terms.iter().any(|t| t.contains("触手")),
        "negated sensual term must be excluded from Turn 2 user_lower and fts_terms: {:?}",
        turn2_signals.fts_terms
    );

    let turn2_res = service
        .plan_world_context(&turn2_req, None)
        .await
        .expect("Turn 2 topic pivot plan succeeds");

    assert!(
        !turn2_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("异种感官书#")),
        "Turn 2 TopicPivot must admit 0 sensual/tentacle/device units: {:?}",
        turn2_res.brief.included_unit_ids
    );
    assert!(
        turn2_res.brief.text.contains("CODEX_P102_MEETING_5")
            && !turn2_res.brief.text.contains("CODEX_P102_CHARTER_1")
            && !turn2_res.brief.text.contains("CODEX_P102_TENTACLE_10")
            && !turn2_res.brief.text.contains("CODEX_P102_DEVICE_11"),
        "Turn 2 <scene_brief> must stay on meeting room with zero sensual leaks: {}",
        turn2_res.brief.text
    );

    // Turn 3: `"继续。"` after Turn 2's TopicPivot must stay non-sensual and inherit ONLY the
    // non-dismissed Turn 2 clause (`回到会议室谈正事`), NEVER Turn 1 or the negated `"触手"`.
    let turn3_req = PlannedWorldContextRequest {
        scoped_books: scoped_books.clone(),
        chat_history: vec![
            (
                "user".to_string(),
                "描写螺纹触手和那个感官装置。".to_string(),
            ),
            (
                "assistant".to_string(),
                "半透明螺纹触手与感官装置缓缓启动。".to_string(),
            ),
            (
                "user".to_string(),
                "不提刚才的触手，回到会议室谈正事。".to_string(),
            ),
            (
                "assistant".to_string(),
                "大家在会议室坐下，开始核对本周补给进度。".to_string(),
            ),
        ],
        user_input: "继续。".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };

    assert_eq!(
        detect_turn_continuity_mode(&turn3_req),
        TurnContinuityMode::Continuation
    );
    let turn3_signals = build_query_signals(&turn3_req);
    assert!(
        !detect_turn_sensual_intent(&turn3_req, &turn3_signals),
        "Turn 3 Continuation after Turn 2 TopicPivot must NOT resurrect sensual intent"
    );
    assert!(
        !turn3_signals.last_user_lower.contains("触手")
            && !turn3_signals.history_lower.contains("触手")
            && !turn3_signals.history_lower.contains("感官装置")
            && !turn3_signals
                .fts_terms
                .iter()
                .any(|t| t.contains("触手") || t.contains("感官装置")),
        "Turn 3 signals must inherit sanitized Turn 2 without negated/pre-pivot terms: last_user={}, history={}, fts={:?}",
        turn3_signals.last_user_lower,
        turn3_signals.history_lower,
        turn3_signals.fts_terms
    );

    let turn3_res = service
        .plan_world_context(&turn3_req, None)
        .await
        .expect("Turn 3 post-pivot continuation plan succeeds");

    assert!(
        !turn3_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("异种感官书#")),
        "Turn 3 Continuation after TopicPivot must admit 0 sensual/tentacle/device units: {:?}",
        turn3_res.brief.included_unit_ids
    );
    assert!(
        turn3_res.brief.text.contains("CODEX_P102_MEETING_5")
            && !turn3_res.brief.text.contains("CODEX_P102_CHARTER_1")
            && !turn3_res.brief.text.contains("CODEX_P102_TENTACLE_10")
            && !turn3_res.brief.text.contains("CODEX_P102_DEVICE_11"),
        "Turn 3 <scene_brief> must stay on meeting room with zero sensual leaks: {}",
        turn3_res.brief.text
    );

    // Also verify Turn 3 when there is no Turn 2 assistant message yet (pivot user turn is last).
    let turn3_no_assist_req = PlannedWorldContextRequest {
        scoped_books,
        chat_history: vec![
            (
                "user".to_string(),
                "描写螺纹触手和那个感官装置。".to_string(),
            ),
            (
                "assistant".to_string(),
                "半透明螺纹触手与感官装置缓缓启动。".to_string(),
            ),
            (
                "user".to_string(),
                "不提刚才的触手，回到会议室谈正事。".to_string(),
            ),
        ],
        user_input: "继续。".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };
    let turn3_no_assist_sig = build_query_signals(&turn3_no_assist_req);
    assert!(
        !detect_turn_sensual_intent(&turn3_no_assist_req, &turn3_no_assist_sig)
            && !turn3_no_assist_sig.recent_scan_lower.contains("触手")
            && !turn3_no_assist_sig.recent_scan_lower.contains("感官装置"),
        "Turn 3 without Turn 2 assistant reply must still stop at Turn 2 pivot boundary: {}",
        turn3_no_assist_sig.recent_scan_lower
    );
}

#[tokio::test]
async fn codex_v4_p1_03_auto_core_pairing_never_resurrects_reconstructor_rejected_core_or_verbatim()
{
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let core_raw = format!(
        "拉菲是白鹰联盟驱动舰娘，核心绝密背景档案「CODEX_P103_REJECTED_CORE_VERBATIM」，{}",
        "舰体编号与机密维护记录详细段落。".repeat(35)
    );
    let outfit_raw = "【服装换装】兔女郎礼服「睡意满满忙碌DAY」带有缎面领结与兔耳发箍「CODEX_P103_OUTFIT_ONLY」。";
    let full_content = format!("{core_raw}\n\n{outfit_raw}");
    let entry = make_entry("角色换装书", 30, "拉菲", &["拉菲"], &full_content, false);
    let core_start = full_content.find(&core_raw).unwrap();
    let core_end = core_start + core_raw.len();
    let outfit_start = full_content.find(outfit_raw).unwrap();
    let outfit_end = outfit_start + outfit_raw.len();

    let core_unit_id = "角色换装书#30#u00:core".to_string();
    let outfit_unit_id = "角色换装书#30#u01:outfit".to_string();

    let bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "角色换装书".to_string(),
            uid: 30,
            content_sha256: entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "拉菲核心简卡".to_string(),
            disambiguation_hints: vec!["白鹰".to_string(), "兔女郎".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![
            CompiledUnit {
                unit_id: core_unit_id.clone(),
                book_name: "角色换装书".to_string(),
                uid: 30,
                content_sha256: entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "character_profile".to_string(),
                exclusive_group: String::new(),
                title: "拉菲 · 核心档案".to_string(),
                compact_text: "拉菲核心档案摘要「CODEX_P103_REJECTED_CORE_COMPACT」。".to_string(),
                activation_condition: "提及拉菲背景时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["拉菲".to_string()],
                byte_start: core_start,
                byte_end: core_end,
                token_count: estimate_tokens_fast(&core_raw),
            },
            CompiledUnit {
                unit_id: outfit_unit_id.clone(),
                book_name: "角色换装书".to_string(),
                uid: 30,
                content_sha256: entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "outfit".to_string(),
                domain_slot: "entity:outfit".to_string(),
                exclusive_group: String::new(),
                title: "拉菲 · 换装礼服".to_string(),
                compact_text: outfit_raw.to_string(),
                activation_condition: "提及兔女郎礼服时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["兔女郎礼服".to_string(), "睡意满满忙碌DAY".to_string()],
                byte_start: outfit_start,
                byte_end: outfit_end,
                token_count: estimate_tokens_fast(outfit_raw),
            },
        ],
        triples: Vec::new(),
    };
    let manifest = CompiledBookManifest {
        book_name: "角色换装书".to_string(),
        book_revision: 1,
        book_role: "character_roster".to_string(),
        domain_summary: "角色核心与换装档案".to_string(),
        skill_slots: Vec::new(),
        entity_count: 1,
        compiled_entry_count: 1,
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo.put_book("角色换装书", 1, vec![entry]).await;
    compiler_repo
        .upsert_compiled_book_bundles(vec![bundle], Some(manifest))
        .await
        .expect("seed compiled character bundle succeeds");

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    let core_id_c = core_unit_id.clone();
    let outfit_id_c = outfit_unit_id.clone();
    let llm = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_characters": [outfit_id_c],
                "rejected_false_positives": [core_id_c],
                "need_verbatim_spans": [core_id_c]
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 45,
        })
    });

    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "角色换装书".to_string())],
                user_input: "描写拉菲这套兔女郎礼服「睡意满满忙碌DAY」的细节。".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm),
        )
        .await
        .expect("rejected core non-resurrection plan succeeds");

    assert!(
        res.brief.included_unit_ids.contains(&outfit_unit_id),
        "selected outfit unit must remain admitted: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        !res.brief.included_unit_ids.contains(&core_unit_id),
        "(b.3) auto core co-pairing must NEVER resurrect Reconstructor-rejected core: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        !res.trace.verbatim_spans_fetched.contains(&core_unit_id),
        "Reconstructor-rejected core must NEVER have its verbatim span fetched: {:?}",
        res.trace.verbatim_spans_fetched
    );
    assert!(
        res.trace
            .rejected_false_positives
            .iter()
            .any(|(uid, _)| uid == &core_unit_id),
        "Reconstructor-rejected core must stay recorded in trace.rejected_false_positives: {:?}",
        res.trace.rejected_false_positives
    );
    assert!(
        res.brief.text.contains("CODEX_P103_OUTFIT_ONLY")
            && !res.brief.text.contains("CODEX_P103_REJECTED_CORE_COMPACT")
            && !res.brief.text.contains("CODEX_P103_REJECTED_CORE_VERBATIM"),
        "<scene_brief> must include only outfit and leak zero rejected core text: {}",
        res.brief.text
    );
    assert!(
        res.trace.diagnostics.iter().any(|d| {
            d.contains("verbatim_span_unadmitted_rejected") && d.contains(&core_unit_id)
        }),
        "rejected core verbatim request must be audited in diagnostics: {:?}",
        res.trace.diagnostics
    );
}

#[tokio::test]
async fn codex_v4_p2_01_short_standalone_fresh_turn_not_misclassified_as_continuation() {
    use super::planner::{
        TurnContinuityMode, build_query_signals, detect_turn_continuity_mode,
        detect_turn_sensual_intent,
    };

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let glove_charter = make_entry(
        "手套世界书",
        1,
        "手套描写引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】描写手套皮革缝线与指节弧度的总纲「CODEX_P201_GLOVE_CHARTER_1」。",
        true,
    );
    let half_finger_glove = make_entry(
        "手套世界书",
        3,
        "五感描写引擎：半指手套",
        &["半指手套"],
        "【五感描写引擎·半指手套】黑色半指手套的腕口按扣与露指触感「CODEX_P201_HALF_GLOVE_3」。",
        false,
    );
    let nsfw_charter = make_entry(
        "人外nsfw",
        1,
        "人外感官引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】人外触手与感官调教描写总纲「CODEX_P201_NSFW_CHARTER_1」。",
        true,
    );
    let tentacle_play = make_entry(
        "人外nsfw",
        10,
        "五感描写引擎：螺纹触手",
        &["触手", "螺纹触手"],
        "【五感描写引擎·螺纹触手】半透明螺纹触手缠绕感官调教「CODEX_P201_TENTACLE_10」。",
        false,
    );

    wi_repo
        .put_book("手套世界书", 1, vec![glove_charter, half_finger_glove])
        .await;
    wi_repo
        .put_book("人外nsfw", 1, vec![nsfw_charter, tentacle_play])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let scoped_books = vec![
        (WorldBookScope::Global, "手套世界书".to_string()),
        (WorldBookScope::Global, "人外nsfw".to_string()),
    ];

    let scenarios = [
        (
            "SFW specific glove turn",
            vec![
                ("user".to_string(), "详细描写半指手套。".to_string()),
                (
                    "assistant".to_string(),
                    "黑色皮革半指手套的缝线与指节弧度清晰可见。".to_string(),
                ),
            ],
        ),
        (
            "Sensual tentacle turn",
            vec![
                (
                    "user".to_string(),
                    "半透明螺纹触手缠住她的脚踝，开启感官调教试炼。".to_string(),
                ),
                (
                    "assistant".to_string(),
                    "半透明螺纹触手沿着小腿缓缓攀附。".to_string(),
                ),
            ],
        ),
    ];

    for (label, history) in scenarios {
        for short_fresh_turn in ["吃饭。", "开会。"] {
            let req = PlannedWorldContextRequest {
                scoped_books: scoped_books.clone(),
                chat_history: history.clone(),
                user_input: short_fresh_turn.to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            };

            assert_eq!(
                detect_turn_continuity_mode(&req),
                TurnContinuityMode::Normal,
                "{label}: short standalone fresh turn `{short_fresh_turn}` must be Normal (NOT Continuation)"
            );
            let signals = build_query_signals(&req);
            assert!(
                !detect_turn_sensual_intent(&req, &signals),
                "{label}: short standalone fresh turn `{short_fresh_turn}` must NOT inherit sensual intent"
            );

            let res = service
                .plan_world_context(&req, None)
                .await
                .expect("short standalone fresh turn plan succeeds");

            assert!(
                res.brief.included_unit_ids.is_empty(),
                "{label}: 0 sensory/glove/tentacle units may bleed into `{short_fresh_turn}`, got {:?}",
                res.brief.included_unit_ids
            );
            assert!(
                !res.brief.text.contains("CODEX_P201_"),
                "{label}: `<scene_brief>` must contain zero leaked sensory text for `{short_fresh_turn}`: {}",
                res.brief.text
            );
        }
    }

    // Explicit continuation cues and pure minimal acks/ellipses still classify as Continuation.
    let base_history = vec![
        ("user".to_string(), "详细描写半指手套。".to_string()),
        (
            "assistant".to_string(),
            "黑色皮革半指手套贴合掌心。".to_string(),
        ),
    ];
    for cont_input in [
        "...",
        "……",
        "嗯。",
        "嗯嗯！",
        "然后？",
        "接着呢",
        "继续呢",
        "go on",
        "more!",
        "再说",
        "多写点",
        "往下写",
    ] {
        let req = PlannedWorldContextRequest {
            scoped_books: scoped_books.clone(),
            chat_history: base_history.clone(),
            user_input: cont_input.to_string(),
            ..Default::default()
        };
        assert_eq!(
            detect_turn_continuity_mode(&req),
            TurnContinuityMode::Continuation,
            "minimal ack / explicit continuation `{cont_input}` must remain Continuation"
        );
    }
}

#[tokio::test]
async fn codex_v4_r2_p1_01_pure_negation_input_never_recalls_negated_topic_on_current_or_next_continuation()
{
    use super::planner::{
        TurnContinuityMode, build_query_signals, detect_turn_continuity_mode,
        detect_turn_sensual_intent, strip_negated_dismissal_clauses,
    };

    assert_eq!(
        strip_negated_dismissal_clauses("不要再写螺纹触手。"),
        (String::new(), true)
    );
    assert_eq!(
        strip_negated_dismissal_clauses("普通句子。"),
        ("普通句子。".to_string(), false)
    );

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let nsfw_charter = make_entry(
        "异种感官书",
        1,
        "异种感官引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】异种触手与感官调教的细腻触感总纲「CODEX_R2_P101_CHARTER_1」。",
        true,
    );
    let tentacle_module = make_entry(
        "异种感官书",
        10,
        "五感描写引擎：螺纹触手",
        &["触手", "螺纹触手"],
        "【五感描写引擎·螺纹触手】半透明螺纹触手攀附与感官刺激描写「CODEX_R2_P101_TENTACLE_10」。",
        false,
    );
    let device_module = make_entry(
        "异种感官书",
        11,
        "五感描写引擎：感官装置",
        &["感官装置"],
        "【五感描写引擎·感官装置】律动感官装置贴合与温热反馈描写「CODEX_R2_P101_DEVICE_11」。",
        false,
    );

    wi_repo
        .put_book(
            "异种感官书",
            1,
            vec![nsfw_charter, tentacle_module, device_module],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let scoped_books = vec![(WorldBookScope::Global, "异种感官书".to_string())];

    // Turn 1: Standalone pure negation `"不要再写螺纹触手。"` must NEVER restore raw text as recall
    // evidence (`is_sensual_turn == false`, no ExactKey fallback, 0 sensory/tentacle units).
    let turn1_req = PlannedWorldContextRequest {
        scoped_books: scoped_books.clone(),
        user_input: "不要再写螺纹触手。".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };
    let turn1_signals = build_query_signals(&turn1_req);
    assert!(
        turn1_signals.active_user_text.is_empty()
            && turn1_signals.user_lower.is_empty()
            && turn1_signals.fts_terms.is_empty(),
        "pure negation must stay empty without restoring raw text: active={:?}, fts={:?}",
        turn1_signals.active_user_text,
        turn1_signals.fts_terms
    );
    assert!(
        !detect_turn_sensual_intent(&turn1_req, &turn1_signals),
        "pure negation input must have is_sensual_turn == false"
    );

    let turn1_res = service
        .plan_world_context(&turn1_req, None)
        .await
        .expect("Turn 1 pure negation plan succeeds");
    assert!(
        turn1_res.brief.included_unit_ids.is_empty(),
        "Turn 1 pure negation must admit 0 sensory/tentacle units: {:?}",
        turn1_res.brief.included_unit_ids
    );
    assert!(
        !turn1_res.brief.text.contains("CODEX_R2_P101_"),
        "Turn 1 pure negation must leak zero sensory text: {}",
        turn1_res.brief.text
    );

    // Pure negation immediately following an earlier sensual turn must also block prior topic bleed.
    let turn1b_req = PlannedWorldContextRequest {
        scoped_books: scoped_books.clone(),
        chat_history: vec![
            (
                "user".to_string(),
                "描写螺纹触手和那个感官装置。".to_string(),
            ),
            (
                "assistant".to_string(),
                "半透明螺纹触手与感官装置缓缓启动。".to_string(),
            ),
        ],
        user_input: "不要再写螺纹触手。".to_string(),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };
    let turn1b_signals = build_query_signals(&turn1b_req);
    assert!(
        !detect_turn_sensual_intent(&turn1b_req, &turn1b_signals)
            && turn1b_signals.active_user_text.is_empty()
            && turn1b_signals.last_user_lower.is_empty()
            && turn1b_signals.history_lower.is_empty(),
        "pure negation after sensual turn must act as a clean barrier: {turn1b_signals:?}"
    );
    let turn1b_res = service
        .plan_world_context(&turn1b_req, None)
        .await
        .expect("pure negation after sensual turn plan succeeds");
    assert!(
        turn1b_res.brief.included_unit_ids.is_empty()
            && !turn1b_res.brief.text.contains("CODEX_R2_P101_"),
        "pure negation after sensual turn must admit 0 sensory units: {:?}",
        turn1b_res.brief.included_unit_ids
    );

    // Turn 2: `"继续。"` after `"不要再写螺纹触手。"` (even preceded by an earlier sensual turn)
    // must treat the pure-dismissal turn as a hard barrier and admit 0 sensory/tentacle units.
    for (label, chat_history) in [
        (
            "with neutral assistant reply",
            vec![
                (
                    "user".to_string(),
                    "描写螺纹触手和那个感官装置。".to_string(),
                ),
                (
                    "assistant".to_string(),
                    "半透明螺纹触手与感官装置缓缓启动。".to_string(),
                ),
                ("user".to_string(), "不要再写螺纹触手。".to_string()),
                (
                    "assistant".to_string(),
                    "好的，我们换个平静的方向。".to_string(),
                ),
            ],
        ),
        (
            "without assistant reply after dismissal",
            vec![
                (
                    "user".to_string(),
                    "描写螺纹触手和那个感官装置。".to_string(),
                ),
                (
                    "assistant".to_string(),
                    "半透明螺纹触手与感官装置缓缓启动。".to_string(),
                ),
                ("user".to_string(), "不要再写螺纹触手。".to_string()),
            ],
        ),
    ] {
        let turn2_req = PlannedWorldContextRequest {
            scoped_books: scoped_books.clone(),
            chat_history,
            user_input: "继续。".to_string(),
            use_llm_reconstructor: false,
            enable_atomic_closure: true,
            ..Default::default()
        };

        assert_eq!(
            detect_turn_continuity_mode(&turn2_req),
            TurnContinuityMode::Continuation,
            "{label}: Turn 2 should classify as Continuation"
        );
        let turn2_signals = build_query_signals(&turn2_req);
        assert!(
            !detect_turn_sensual_intent(&turn2_req, &turn2_signals),
            "{label}: Turn 2 Continuation after pure dismissal must stay non-sensual"
        );
        assert!(
            turn2_signals.last_user_lower.is_empty()
                && !turn2_signals.history_lower.contains("触手")
                && !turn2_signals.history_lower.contains("感官装置")
                && !turn2_signals.recent_scan_lower.contains("触手")
                && !turn2_signals.recent_scan_lower.contains("感官装置")
                && !turn2_signals
                    .fts_terms
                    .iter()
                    .any(|t| t.contains("触手") || t.contains("感官装置")),
            "{label}: pre-dismissal and negated terms must NEVER bleed into Turn 2 signals: last_user={:?}, history={:?}, fts={:?}",
            turn2_signals.last_user_lower,
            turn2_signals.history_lower,
            turn2_signals.fts_terms
        );

        let turn2_res = service
            .plan_world_context(&turn2_req, None)
            .await
            .expect("Turn 2 continuation plan succeeds");
        assert!(
            turn2_res.brief.included_unit_ids.is_empty(),
            "{label}: Turn 2 Continuation after pure dismissal must admit 0 sensory/tentacle units: {:?}",
            turn2_res.brief.included_unit_ids
        );
        assert!(
            !turn2_res.brief.text.contains("CODEX_R2_P101_"),
            "{label}: Turn 2 Continuation must leak zero sensory text: {}",
            turn2_res.brief.text
        );
    }
}

#[tokio::test]
async fn codex_v4_r2_p2_01_reconstructor_explicit_rejection_with_colliding_reason_not_resurrected_by_charter_co_admission()
{
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let charter = make_entry(
        "感官协同书",
        1,
        "五感描写引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】丝袜与足尖微距描写的通用总纲「CODEX_R2_P201_CHARTER_1」。",
        true,
    );
    let module = make_entry(
        "感官协同书",
        2,
        "五感描写引擎：丝袜足尖特写",
        &["丝袜", "足尖"],
        "【五感描写引擎·丝袜足尖】尼龙丝袜织纹与足尖微距触感特写「CODEX_R2_P201_MODULE_2」。",
        false,
    );
    wi_repo
        .put_book("感官协同书", 1, vec![charter, module])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    let llm = MockCompilerLlm::new(|req| {
        let slate_ids = extract_slate_unit_ids(&req.user_prompt);
        let charter_id = slate_ids
            .iter()
            .find(|id| id.starts_with("感官协同书#1#"))
            .cloned()
            .expect("sensual Candidate Slate must include same-book charter");
        let module_id = slate_ids
            .iter()
            .find(|id| id.starts_with("感官协同书#2#"))
            .cloned()
            .expect("sensual Candidate Slate must include matched sensory module");

        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [module_id],
                "rejected_false_positives": [
                    {
                        "unit_id": charter_id,
                        "reason": "sensory_craft_suppressed_in_ordinary_scene"
                    }
                ]
            })
            .to_string(),
            prompt_tokens: 190,
            completion_tokens: 55,
        })
    });

    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "感官协同书".to_string())],
                user_input: "她赤足踏在木地板上，慢镜头微距特写丝袜与足尖触碰。".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm),
        )
        .await
        .expect("explicit charter rejection plan succeeds");

    assert!(
        res.brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("感官协同书#2#")),
        "selected sensory module must remain admitted: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        !res.brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("感官协同书#1#")),
        "(b.2) must NOT resurrect a charter explicitly rejected by Reconstructor even with colliding reason: {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.brief.text.contains("CODEX_R2_P201_MODULE_2")
            && !res.brief.text.contains("CODEX_R2_P201_CHARTER_1"),
        "<scene_brief> must include module and exclude Reconstructor-rejected charter: {}",
        res.brief.text
    );
    assert!(
        res.trace.rejected_false_positives.iter().any(|(id, reason)| {
            id.starts_with("感官协同书#1#")
                && reason == "sensory_craft_suppressed_in_ordinary_scene"
        }),
        "explicit Reconstructor rejection record must be preserved in trace: {:?}",
        res.trace.rejected_false_positives
    );
}

#[tokio::test]
async fn codex_v4_r2_p2_02_unified_verbatim_rejection_blocks_auto_rule_and_selected_detail_verbatim_for_rejected_unit()
{
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let contract_raw = format!(
        "【每回合强制契约】输出必须保持角色人称稳定并附带状态栏摘要。\n{}\n绝密尾段原文条款「CODEX_R2_P202_CONTRACT_RAW_VERBATIM_ONLY」。",
        "每回合状态栏字段、人称约束、防全知条款与格式化校验细则说明。".repeat(28)
    );
    let contract_entry = make_entry(
        "契约规范书",
        1,
        "每回合输出契约",
        &[],
        &contract_raw,
        true,
    );
    let contract_unit_id = "契约规范书#1#u00:contract".to_string();

    let outfit_raw = format!(
        "【角色礼服细节】圣路易斯的深海蓝晚礼服细节记录。\n{}\n裙摆暗袋绣有精确编号「CODEX_R2_P202_OUTFIT_RAW_VERBATIM_ALLOWED」。",
        "丝绒剪裁与银链肩饰在晚宴灯光下的织纹质感描写。".repeat(28)
    );
    let outfit_entry = make_entry(
        "契约规范书",
        2,
        "圣路易斯",
        &["圣路易斯"],
        &outfit_raw,
        false,
    );
    let outfit_unit_id = "契约规范书#2#u00:outfit".to_string();

    let contract_compact = "每回合保持角色锚定与状态栏规范「CODEX_R2_P202_CONTRACT_COMPACT_ONLY」。";
    let outfit_compact = "圣路易斯身穿深海蓝丝绒晚礼服。";
    assert!(
        estimate_tokens_fast(&contract_raw) > estimate_tokens_fast(contract_compact) + 100,
        "contract unit must be compressed beyond both rule and detail thresholds"
    );
    assert!(
        estimate_tokens_fast(&outfit_raw) > estimate_tokens_fast(outfit_compact) + 100,
        "outfit unit must be compressed beyond detail threshold"
    );

    let contract_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "契约规范书".to_string(),
            uid: 1,
            content_sha256: contract_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "每回合强制输出契约".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: contract_unit_id.clone(),
            book_name: "契约规范书".to_string(),
            uid: 1,
            content_sha256: contract_entry.content_sha256.clone(),
            unit_kind: UnitKind::SkillDirective,
            facet: "contract".to_string(),
            domain_slot: "turn_contract".to_string(),
            exclusive_group: String::new(),
            title: "每回合输出契约".to_string(),
            compact_text: contract_compact.to_string(),
            activation_condition: "每回合强制生效".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["输出契约".to_string(), "条款".to_string()],
            byte_start: 0,
            byte_end: contract_raw.len(),
            token_count: estimate_tokens_fast(&contract_raw),
        }],
        triples: Vec::new(),
    };

    let outfit_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "契约规范书".to_string(),
            uid: 2,
            content_sha256: outfit_entry.content_sha256.clone(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "圣路易斯礼服档案".to_string(),
            disambiguation_hints: vec!["晚礼服".to_string()],
            guarded_external_predicate: None,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: outfit_unit_id.clone(),
            book_name: "契约规范书".to_string(),
            uid: 2,
            content_sha256: outfit_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "outfit".to_string(),
            domain_slot: "entity:outfit".to_string(),
            exclusive_group: String::new(),
            title: "圣路易斯 · 晚礼服".to_string(),
            compact_text: outfit_compact.to_string(),
            activation_condition: "提及圣路易斯礼服细节时启用".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["晚礼服".to_string(), "编号".to_string()],
            byte_start: 0,
            byte_end: outfit_raw.len(),
            token_count: estimate_tokens_fast(&outfit_raw),
        }],
        triples: Vec::new(),
    };

    let manifest = CompiledBookManifest {
        book_name: "契约规范书".to_string(),
        book_revision: 1,
        book_role: "character_rules".to_string(),
        domain_summary: "角色专属每回合契约与礼服设定".to_string(),
        skill_slots: vec!["turn_contract".to_string()],
        entity_count: 1,
        compiled_entry_count: 2,
        updated_at_ms: 1_700_000_000_000,
    };

    wi_repo
        .put_book("契约规范书", 1, vec![contract_entry, outfit_entry])
        .await;
    compiler_repo
        .upsert_compiled_book_bundles(vec![contract_bundle, outfit_bundle], Some(manifest))
        .await
        .expect("seed compiled contract + outfit bundles succeeds");

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // Case A: Only the rejected compressed non-Global `turn_contract` is pinned by (b.1) on a
    // concrete detail question -> BOTH compressed rule auto-verbatim AND deterministic detail
    // `selected_pool` must skip it; compact form remains pinned for contract safety.
    let contract_id_a = contract_unit_id.clone();
    let llm_only_rejected_contract = MockCompilerLlm::new(move |req| {
        let slate_ids = extract_slate_unit_ids(&req.user_prompt);
        assert!(
            slate_ids.contains(&contract_id_a),
            "pinned non-Global turn_contract must be in Candidate Slate: {slate_ids:?}"
        );
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [],
                "selected_characters": [],
                "rejected_false_positives": [
                    { "unit_id": contract_id_a, "reason": "explicitly_rejected_by_reconstructor" }
                ],
                "need_verbatim_spans": [contract_id_a]
            })
            .to_string(),
            prompt_tokens: 170,
            completion_tokens: 42,
        })
    });

    let res_a = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "契约规范书".to_string())],
                user_input: "请告诉我具体条款和编号细节是什么？".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm_only_rejected_contract),
        )
        .await
        .expect("Case A unified verbatim rejection plan succeeds");

    assert!(
        res_a.brief.included_unit_ids.contains(&contract_unit_id),
        "Case A: (b.1) must still pin non-Global turn_contract in compact form: {:?}",
        res_a.brief.included_unit_ids
    );
    assert!(
        res_a.trace.verbatim_spans_fetched.is_empty(),
        "Case A: neither rule auto-verbatim nor detail selected_pool may fetch rejected unit: {:?}",
        res_a.trace.verbatim_spans_fetched
    );
    assert!(
        res_a.brief.text.contains("CODEX_R2_P202_CONTRACT_COMPACT_ONLY")
            && !res_a
                .brief
                .text
                .contains("CODEX_R2_P202_CONTRACT_RAW_VERBATIM_ONLY"),
        "Case A: <scene_brief> must keep compact contract and never inject raw verbatim span: {}",
        res_a.brief.text
    );
    assert!(
        res_a
            .trace
            .rejected_false_positives
            .iter()
            .any(|(id, _)| id == &contract_unit_id),
        "Case A: explicit Reconstructor rejection record must be preserved: {:?}",
        res_a.trace.rejected_false_positives
    );

    // Case B: Alongside a non-rejected compressed entity (`outfit`), deterministic detail verbatim
    // still fetches `outfit` while continuing to block the Reconstructor-rejected `turn_contract`.
    let contract_id_b = contract_unit_id.clone();
    let outfit_id_b = outfit_unit_id.clone();
    let llm_mixed = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": [],
                "selected_characters": [outfit_id_b],
                "rejected_false_positives": [contract_id_b],
                "need_verbatim_spans": []
            })
            .to_string(),
            prompt_tokens: 185,
            completion_tokens: 48,
        })
    });

    let res_b = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "契约规范书".to_string())],
                user_input: "请告诉我圣路易斯礼服的具体编号和条款细节是什么？".to_string(),
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm_mixed),
        )
        .await
        .expect("Case B unified verbatim rejection plan succeeds");

    assert!(
        res_b.brief.included_unit_ids.contains(&contract_unit_id)
            && res_b.brief.included_unit_ids.contains(&outfit_unit_id),
        "Case B: both pinned compact contract and selected outfit must be admitted: {:?}",
        res_b.brief.included_unit_ids
    );
    assert_eq!(
        res_b.trace.verbatim_spans_fetched,
        vec![outfit_unit_id.clone()],
        "Case B: only non-rejected compressed outfit may be fetched verbatim, never rejected contract"
    );
    assert!(
        res_b
            .brief
            .text
            .contains("CODEX_R2_P202_CONTRACT_COMPACT_ONLY")
            && !res_b
                .brief
                .text
                .contains("CODEX_R2_P202_CONTRACT_RAW_VERBATIM_ONLY")
            && res_b
                .brief
                .text
                .contains("CODEX_R2_P202_OUTFIT_RAW_VERBATIM_ALLOWED"),
        "Case B: <scene_brief> must fetch outfit verbatim while blocking rejected contract raw span: {}",
        res_b.brief.text
    );
}
