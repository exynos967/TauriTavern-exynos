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
    BriefTokenCount, ChatCompletionCompilerLlmClient, CompileBooksOptions, CompilerLlmRequest,
    CompilerLlmResponse, PlannedWorldContextRequest, WorldCompilerLlmClient, WorldCompilerService,
    WorldEntryRuntimeEvaluator, sanitize_error_for_log, sanitize_text_for_log,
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
    compute_entry_compile_fingerprint,
};
use tt_domain::models::world_info::distill::{estimate_tokens_fast, refresh_entry_derived_fields};
use tt_domain::models::world_info::{
    SelectiveLogic, WorldBookMeta, WorldBookScope, WorldEntry, WorldEntryL1Source,
};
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
    BookIrFreshnessSummary, BookManifestUpdate, CompiledUnitFtsHit, WorldCompilerRepository,
};
use tt_ports::repositories::world_info_repository::{
    WorldBookReplaceMode, WorldEntryFtsHit, WorldEntryHeader, WorldInfoRepository,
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
        let entry_ref = books.entry(book_name.to_string()).or_insert_with(|| {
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
        self.entries.lock().await.retain(|(b, _), _| b != book_name);
        self.units
            .lock()
            .await
            .retain(|_, u| u.book_name != book_name);
        self.triples
            .lock()
            .await
            .retain(|t| t.book_name != book_name);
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
async fn offline_compiler_caches_by_sha_filters_non_foreground_breaks_sql_and_enriches_preserving_spans()
 {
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
    let nian_entry = make_entry(
        "明日方舟",
        1,
        "年",
        &["年", "Nian"],
        &long_nian_content,
        false,
    );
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
        .compile_books(
            &["明日方舟".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
        .compile_books(
            &["明日方舟".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
                ..Default::default()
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
        .compile_books(
            &["明日方舟".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
                ..Default::default()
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
            vec![
                nian_entry.clone(),
                jiedeng_entry.clone(),
                mvu_entry,
                sql_entry,
            ],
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
            input_fingerprint: compute_entry_compile_fingerprint(&nian_entry),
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
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&jiedeng_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "借灯渡劫：突破境界须借三盏魂灯，七日内还灯油。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            compact_text: "突破境界或引动天劫时必须向阴司借三盏续命魂灯，七日内归还灯油。"
                .to_string(),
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
            requires_runtime_eval: false,
        }],
        triples: Vec::new(),
    };

    let mvu_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "融合世界".to_string(),
            uid: 3,
            content_sha256: "mvu".to_string(),
            input_fingerprint: String::new(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::Executable,
            audience: EntryAudience::BackgroundUpdaterOnly,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: String::new(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            input_fingerprint: String::new(),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::Executable,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: String::new(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: Some("guarded_sql_if_predicate".to_string()),
            requires_runtime_eval: false,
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
        user_input: "她赤足踏在木地板上，镜头慢镜头特写足部丝袜与足尖微距触觉。".to_string(),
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
    let hidden_detail =
        "裙摆最内侧暗袋旁用银丝绣着精确编号「AZ-0419-STARLIGHT」与铭文「星辉永不坠落」。";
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
        .compile_books(
            &["碧蓝航线".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
    assert!(
        llm_res
            .trace
            .verbatim_spans_fetched
            .contains(&outfit_unit.unit_id),
        "explicitly requested outfit span must be fetched verbatim: {:?}",
        llm_res.trace.verbatim_spans_fetched
    );
    assert!(
        !llm_res
            .trace
            .verbatim_spans_fetched
            .iter()
            .any(|id| id.contains(":abilities")),
        "unselected combat span must NOT be fetched verbatim: {:?}",
        llm_res.trace.verbatim_spans_fetched
    );
    assert!(llm_res.brief.text.contains("AZ-0419-STARLIGHT"));
    assert!(
        !llm_res.brief.text.contains("三联装152毫米主炮"),
        "unrelated huge combat section must NOT be dumped when only outfit span was requested"
    );

    // 3. Even if the LLM omits `need_verbatim_spans` while selecting the compressed outfit unit,
    //    full-first hydration + deterministic safety net still fetches the selected outfit span
    //    without pulling the unselected combat section!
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
    assert!(
        rescued_res
            .trace
            .verbatim_spans_fetched
            .contains(&outfit_unit.unit_id),
        "forgetful LLM rescue must still fetch selected compressed outfit verbatim: {:?}",
        rescued_res.trace.verbatim_spans_fetched
    );
    assert!(
        !rescued_res
            .trace
            .verbatim_spans_fetched
            .iter()
            .any(|id| id.contains(":abilities")),
        "forgetful LLM rescue must NOT fetch unselected combat span: {:?}",
        rescued_res.trace.verbatim_spans_fetched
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
                "Upstream error 400: unsupported parameter `response_format` json_object"
                    .to_string(),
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
async fn chat_completion_llm_client_resolves_custom_oai_settings_retries_response_format_and_supports_chat_messages()
 {
    let chat_repo = Arc::new(RecordingChatRepo {
        recorded: Mutex::new(Vec::new()),
        reject_response_format_once: AtomicUsize::new(1),
    });
    let settings_repo: Arc<dyn SettingsRepository> = Arc::new(StubSettingsRepo::from_json(json!({
        "oai_settings": {
            "custom_url": "https://relay.example.com/v1"
        }
    })));
    let secret_repo: Arc<dyn SecretRepository> = Arc::new(TestSecretRepository::active(
        SecretKeys::CUSTOM,
        "sk-test-secret",
    ));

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

    let client =
        ChatCompletionCompilerLlmClient::new(chat_service, settings_repo, "deepseek-flash", None);

    // 1. json_mode=true sends response_format and gracefully retries once without it upon rejection.
    let resp = client
        .complete(CompilerLlmRequest {
            system_prompt: "Return JSON".to_string(),
            user_prompt: "Ping".to_string(),
            followup_messages: Vec::new(),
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
    wi_repo
        .upsert_entry("融合世界", style_entry.clone())
        .await
        .unwrap();
    let style_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "融合世界".to_string(),
            uid: 5,
            content_sha256: style_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&style_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "克制电影感文风".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&style_entry_2),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "环境留白节奏".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
        scoped_books: vec![(WorldBookScope::Character, "融合世界".to_string())],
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
        .compile_books(
            &["明日方舟".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
                ..Default::default()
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
                ..Default::default()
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
async fn planner_preserves_gameplay_mechanics_verbatim_with_atomic_rule_closure_against_brevity_bias()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let span0_text = format!(
        "<触发与禁忌>\n{}\n反常识硬性禁忌：渡劫时严禁点燃普通灯烛或灵石火把，必须提前向阴司典当行借来「霜骨灯」引路，否则天雷直劈识海。\n</触发与禁忌>",
        "凡修士临近筑基结丹或强行冲关破境之际，天地气机倒悬，周边十里阴气汇聚，寻常护体阵法皆会失效。".repeat(3)
    );
    let span1_text = format!(
        "<三步借灯仪式>\n{}\n第二步须面向北冥诵念完整誓词：「我愿忘却此身姓名」，少一字则魂灯自熄，仪式立刻反噬。\n</三步借灯仪式>",
        "借灯仪式共分三步：第一步以指尖血绘引魂符于眉心，第三步将三缕灵识封入灯芯维持明灭不绝。"
            .repeat(3)
    );
    let span2_text = format!(
        "<渡劫余波与惩罚>\n{}\n硬性时限：渡劫结束后魂灯借期严格限定为「三个时辰」，逾期未归还灯油者将永久丧失感灵经脉。\n</渡劫余波与惩罚>",
        "天劫散尽之后周身雷煞未清，修士不得立刻闭关疗伤，须趁灯火尚明沿着阴司古道原路返还灯盏。"
            .repeat(3)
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
    wi_repo
        .put_book("修仙规则", 1, vec![rule_entry.clone()])
        .await;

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
            input_fingerprint: compute_entry_compile_fingerprint(&rule_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "借灯渡劫三段规则：突破境界须借灯行仪式并限期归还。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
    let schwarz_content =
        "黑是汐斯塔城主府保镖，常年穿着黑色防风战术披风，手持重型弩箭守护锡兰小姐。";
    let w_content = "W是行事莫测的萨卡兹雇佣兵，从不盲从任何命令，擅长布置源石诡雷与定时炸药。";

    let amiya = make_entry(
        "明日方舟",
        1,
        "阿米娅",
        &["阿米娅", "Amiya"],
        amiya_content,
        false,
    );
    let schwarz = make_entry("明日方舟", 2, "黑", &["黑"], schwarz_content, false);
    let w_entry = make_entry("明日方舟", 3, "W", &["W"], w_content, false);
    wi_repo
        .put_book(
            "明日方舟",
            1,
            vec![amiya.clone(), schwarz.clone(), w_entry.clone()],
        )
        .await;

    let make_entity_bundle =
        |entry: &WorldEntry, hints: &[&str], title: &str| CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: entry.book_name.clone(),
                uid: entry.uid,
                content_sha256: entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LlmCompiled,
                core_card: entry.content.clone(),
                disambiguation_hints: hints.iter().map(|s| (*s).to_string()).collect(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            });
        }
        bundles.push(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "角色大杂烩".to_string(),
                uid,
                content_sha256: entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(&entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LlmCompiled,
                core_card: format!("{ch}（{hint}）"),
                disambiguation_hints: vec![hint.to_string()],
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&amiya_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "阿米娅：罗德岛领袖。".to_string(),
            disambiguation_hints: vec!["罗德岛".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            })
            .collect(),
        triples: Vec::new(),
    });
    raw_entries.push(amiya_entry);

    // 1 constant (blue-light) zero-keyword gameplay_mechanics entry to verify reserved visibility.
    let mech_content = "【秘境封灵法则】进入秘境后所有灵器自动封印，仅凭骨笛解封。";
    let mech_entry = make_entry(
        "角色大杂烩",
        9,
        "玩法机制：秘境封灵",
        &["秘境封灵"],
        mech_content,
        true,
    );
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "角色大杂烩".to_string(),
            uid: 9,
            content_sha256: mech_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&mech_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "秘境封灵法则".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
        scoped_books: vec![(WorldBookScope::Character, "角色大杂烩".to_string())],
        chat_history: vec![
            (
                "user".to_string(),
                "OLD_TURN_1_SHOULD_NOT_BE_INCLUDED".to_string(),
            ),
            (
                "assistant".to_string(),
                "OLD_TURN_2_SHOULD_NOT_BE_INCLUDED".to_string(),
            ),
            ("user".to_string(), "RECENT_TURN_3_INCLUDED".to_string()),
            (
                "assistant".to_string(),
                "RECENT_TURN_4_INCLUDED".to_string(),
            ),
        ],
        user_input: "今年黑夜起风下雨，白雾映着红灯，阿米娅站在廊下。".to_string(),
        use_llm_reconstructor: true,
        adaptive_retrieval_agent_enabled: false,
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
    assert!(
        !sent
            .user_prompt
            .contains("OLD_TURN_1_SHOULD_NOT_BE_INCLUDED")
    );
    assert!(
        !sent
            .user_prompt
            .contains("OLD_TURN_2_SHOULD_NOT_BE_INCLUDED")
    );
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
            format!(
                "【{heading}详述】玄渊界古老典籍中关于{heading}的繁复仪式仪轨与环境气机流转记录。"
            )
            .repeat(3)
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
            requires_runtime_eval: false,
        });
    }

    let bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "玄渊界玩法书".to_string(),
            uid: 200,
            content_sha256: rule_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&rule_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "五段借灯渡劫完整玩法规则。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
        .compile_books(
            &["元测试书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
        .compile_books(
            &["元测试书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
        .compile_books(
            &["元测试书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(third.entries_skipped_cached, 3);
}

#[tokio::test]
async fn p1_02_planner_auto_refreshes_on_mutation_addition_deletion_and_rejects_live_verbatim_hash_mismatch()
 {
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
        .compile_books(
            &["动态世界".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
    let outfit_padding =
        "深海蓝丝绒礼服，裙摆暗纹缀有星辰流苏与细密银线刺绣，在甲板夜风下泛起微光。".repeat(5);
    let detail_content = format!(
        "<基础档案>\n{}\n</基础档案>\n\n<礼服与配饰>\n{}\n内侧编号：VERBATIM-SAFE-7788。\n</礼服与配饰>",
        "海伦娜是白鹰轻巡洋舰，配备先进的SG对海搜索雷达，性格温和细腻。".repeat(10),
        outfit_padding,
    );
    let helena = make_entry("校验书", 10, "海伦娜", &["海伦娜"], &detail_content, false);
    wi_repo.put_book("校验书", 1, vec![helena.clone()]).await;
    service
        .compile_books(
            &["校验书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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

    let long_body =
        "白金是卡西米尔无胄盟出身的狙击干员，手持复合反曲弓，擅长远程压制与隐蔽狙杀。".repeat(12);
    let entry = make_entry("冲突书", 1, "白金", &["白金"], &long_body, false);
    wi_repo.put_book("冲突书", 1, vec![entry]).await;
    compiler_repo
        .set_live_book_revision("冲突书", Some(1))
        .await;

    // 1. Initial local compile publishes once atomically.
    let initial = service
        .compile_books(
            &["冲突书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("initial local compile succeeds");
    assert_eq!(initial.entries_compiled_local, 1);
    assert_eq!(compiler_repo.publish_call_count(), 1);

    // 2. Unchanged incremental compile is a fast cached no-op (does NOT republish).
    let noop = service
        .compile_books(
            &["冲突书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
                ..Default::default()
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
async fn p1_04_unified_admission_gate_blocks_llm_reconstructor_quarantine_sensory_and_verbatim_bypasses()
 {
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
        .put_book("门禁书", 1, vec![amiya, schwarz, sensory, prose_a, prose_b])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    service
        .compile_books(
            &["门禁书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
        scoped_books: vec![(WorldBookScope::Character, "门禁书".to_string())],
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
        .compile_books(
            &["去重书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
        .compile_books(
            &["去重书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
async fn p1_06_seven_unit_gameplay_mechanics_retains_selected_tail_and_enforces_atomic_group_budget()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let sections = [
        (
            "第一阶段",
            "第一阶段条款：踏入禁地前须以霜盐画圆，标记「PHASE-01-SALT」。",
            "PHASE-01-SALT",
        ),
        (
            "第二阶段",
            "第二阶段条款：熄灭随身油灯改持骨灯，标记「PHASE-02-LAMP」。",
            "PHASE-02-LAMP",
        ),
        (
            "第三阶段",
            "第三阶段条款：向北叩首三声默念密语，标记「PHASE-03-OATH」。",
            "PHASE-03-OATH",
        ),
        (
            "第四阶段",
            "第四阶段条款：投掷2d6判定心境稳定度，标记「PHASE-04-DICE」。",
            "PHASE-04-DICE",
        ),
        (
            "第五阶段",
            "第五阶段条款：遭遇幻影时不得回头应答，标记「PHASE-05-ECHO」。",
            "PHASE-05-ECHO",
        ),
        (
            "第六阶段",
            "第六阶段条款：破境瞬间须封存三缕魂火，标记「PHASE-06-SOUL」。",
            "PHASE-06-SOUL",
        ),
        (
            "第七终局惩罚",
            "第七终局惩罚条款：逾期归还灯油将触发终局铁律「PHASE-07-FINAL-PENALTY」。",
            "PHASE-07-FINAL-PENALTY",
        ),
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
        .put_book(
            "七段秘境书",
            1,
            vec![rule_entry.clone(), char_entry.clone()],
        )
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
            requires_runtime_eval: false,
        });
    }

    let rule_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "七段秘境书".to_string(),
            uid: 300,
            content_sha256: rule_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&rule_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "七段禁地仪式完整玩法规则。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&char_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: char_entry.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
        .compile_books(
            &["分批书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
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
                ..Default::default()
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
        assert!(
            !diag.contains("sk-leak999888"),
            "leaked api key in diagnostic: {diag}"
        );
        assert!(
            !diag.contains("admin:pw"),
            "leaked basic auth in diagnostic: {diag}"
        );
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
    assert!(
        !unit6
            .compact_text
            .contains("NEVER_ALLOWED_TO_OVERWRITE_BATCH1")
    );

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
                ..Default::default()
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
async fn round2_p1_01_deleted_book_deletes_stale_manifest_and_excludes_from_reconstructor_books_prompt()
 {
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
    compiler_repo.set_live_book_revision("已删旧书", None).await;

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
                adaptive_retrieval_agent_enabled: false,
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
    assert!(
        prompt.contains("BOOKS:\n"),
        "expected BOOKS section: {prompt}"
    );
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
async fn round2_p1_03_canonical_slot_routing_reroutes_misplaced_gameplay_mechanics_for_closure_and_verbatim()
 {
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
        .put_book(
            "错槽规则书",
            1,
            vec![rule_entry.clone(), char_entry.clone()],
        )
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
            input_fingerprint: compute_entry_compile_fingerprint(&rule_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "灵契三律玩法规则。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            },
        ],
        triples: Vec::new(),
    };

    let char_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "错槽规则书".to_string(),
            uid: 501,
            content_sha256: char_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&char_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: char_entry.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
            .any(|d| d.contains("canonical_slot_rerouted")
                && d.contains("错槽规则书#500#u00:mechanics")),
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
                ..Default::default()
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
                ..Default::default()
            },
            Some(&override_attempt_llm),
        )
        .await
        .expect("cached compile succeeds");
    assert_eq!(second_report.entries_skipped_cached, 2);
    assert_eq!(second_report.entries_compiled_llm, 0);
    assert_eq!(second_report.entries_compiled_local, 0);
    assert_eq!(override_attempt_llm.call_count(), llm_calls_after_first);
    assert_eq!(
        compiler_repo.publish_call_count(),
        publish_calls_after_first
    );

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
            input_fingerprint: compute_entry_compile_fingerprint(&entry_a),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星陨赌局玩法机制。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            },
        ],
        triples: Vec::new(),
    };

    let bundle_b = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "闭包互斥书".to_string(),
            uid: 601,
            content_sha256: entry_b.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&entry_b),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_b.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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

    let full_subdelims = "https://demo:fake'pass(1);2,3!$&*+=@example.invalid/v1?api_key=secret123";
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

    let ipv6_url = "https://demo:fake'pass(1);2,3!$&*+=@[2001:db8::1]:8443/v1?api_key=secret123";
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
async fn round4_p1_01_post_closure_exclusivity_does_not_drop_entry_c_when_entry_a_fails_after_closure()
 {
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
            input_fingerprint: compute_entry_compile_fingerprint(&entry_a),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星环誓约玩法机制。".to_string(),
            disambiguation_hints: vec!["星环誓约主控规则".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            },
        ],
        triples: Vec::new(),
    };

    let bundle_b = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "互斥竞争书".to_string(),
            uid: 701,
            content_sha256: entry_b.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&entry_b),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_b.content.clone(),
            disambiguation_hints: vec!["星陨赌局".to_string(), "星环誓约主控规则".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
        }],
        triples: Vec::new(),
    };

    let bundle_c = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "互斥竞争书".to_string(),
            uid: 702,
            content_sha256: entry_c.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&entry_c),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_c.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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

    for (label, res) in [
        ("LLM path", &res_llm),
        ("deterministic local path", &res_local),
    ] {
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
            !res.brief
                .included_unit_ids
                .iter()
                .any(|id| id == a0_id || id == a1_id),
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
                input_fingerprint: compute_entry_compile_fingerprint(&entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&amiya_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: amiya_content.to_string(),
            disambiguation_hints: vec!["罗德岛".to_string(), "干员".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&mech_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "深渊掷骰完整双阶段玩法机制。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
        skill_slots: vec![
            "sensory_craft".to_string(),
            "gameplay_mechanics".to_string(),
        ],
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
async fn safe_verbatim_promotion_admits_selected_entry_sibling_while_blocking_adversarial_bypasses()
{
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
                input_fingerprint: compute_entry_compile_fingerprint(&laffey_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: core_span.to_string(),
                disambiguation_hints: vec!["白鹰".to_string(), "驱逐舰".to_string()],
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                    requires_runtime_eval: false,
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
                    trigger_intents: vec!["睡意满满忙碌DAY".to_string(), "兔女郎".to_string()],
                    byte_start: v_start,
                    byte_end: v_end,
                    token_count: estimate_tokens_fast(&deep_voice_span),
                    requires_runtime_eval: false,
                },
            ],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 436,
                content_sha256: schwarz_entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(&schwarz_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: schwarz_entry.content.clone(),
                disambiguation_hints: vec!["汐斯塔".to_string(), "锡兰".to_string()],
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 437,
                content_sha256: sensory_entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(&sensory_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: sensory_entry.content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 438,
                content_sha256: prose_a_entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(&prose_a_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: prose_a_entry.content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 439,
                content_sha256: prose_b_entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(&prose_b_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: prose_b_entry.content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        },
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "碧蓝航线加强版".to_string(),
                uid: 440,
                content_sha256: rejected_entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(&rejected_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: rejected_entry.content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                scoped_books: vec![(WorldBookScope::Character, "碧蓝航线加强版".to_string())],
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
            !res.brief
                .included_unit_ids
                .iter()
                .any(|id| id == blocked_id),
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
                requires_runtime_eval: false,
            });
        }
        bundles.push(CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "明日方舟压测".to_string(),
                uid: idx,
                content_sha256: entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(&entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: core_text,
                disambiguation_hints: vec!["罗德岛".to_string()],
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
    let nian_entry = make_entry(
        "明日方舟压测",
        999,
        "年",
        &["年", "Nian"],
        &nian_full,
        false,
    );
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
            requires_runtime_eval: false,
        });
    }
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "明日方舟压测".to_string(),
            uid: 999,
            content_sha256: nian_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&nian_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: nian_core.to_string(),
            disambiguation_hints: vec!["岁家".to_string(), "炎国".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&dusk_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: dusk_text.to_string(),
            disambiguation_hints: vec!["墨山".to_string(), "青砚".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
    let compact_titles = [
        "石阵契约 · 启阵条件",
        "石阵契约 · 检定流程",
        "石阵契约 · 违约反噬",
    ];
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
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
                input_fingerprint: compute_entry_compile_fingerprint(&compact_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LlmCompiled,
                core_card: "石阵契约紧凑规则".to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                input_fingerprint: compute_entry_compile_fingerprint(&rulebook_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::ProceduralSkill,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LlmCompiled,
                core_card: "白银之城六章大型规则书".to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
    assert!(
        rulebook_elastic_res
            .brief
            .text
            .contains("CORE-INVARIANT-U00")
    );
    assert!(
        rulebook_elastic_res
            .brief
            .text
            .contains("CHAPTER-STEALTH-P1-U02")
    );
    assert!(
        rulebook_elastic_res
            .brief
            .text
            .contains("CHAPTER-STEALTH-P2-U03")
    );
    assert!(
        !rulebook_elastic_res
            .brief
            .text
            .contains("CHAPTER-ALCHEMY-U01")
    );
    assert!(
        !rulebook_elastic_res
            .brief
            .text
            .contains("CHAPTER-COUNCIL-U04")
    );
    assert!(
        !rulebook_elastic_res
            .brief
            .text
            .contains("CHAPTER-TRADE-U05")
    );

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

    // Direct unit checks of the elastic safety ceiling policy & explicit cap semantics.
    assert_eq!(resolve_effective_token_budget(None, 0, Some(32_000)), 9600);
    assert_eq!(resolve_effective_token_budget(None, 0, None), 6000);
    assert_eq!(resolve_effective_token_budget(None, 700, None), 700);
    assert_eq!(resolve_effective_token_budget(None, 700, Some(32_000)), 700);
    assert_eq!(resolve_effective_token_budget(None, 0, Some(4_000)), 1200);
    assert_eq!(
        resolve_effective_token_budget(None, 0, Some(128_000)),
        38_400
    );
    assert_eq!(resolve_effective_token_budget(Some(0), 700, None), 0);
    assert_eq!(
        resolve_effective_token_budget(Some(0), 700, Some(32_000)),
        0
    );
    assert_eq!(
        resolve_effective_token_budget(Some(500), 0, Some(32_000)),
        500
    );
    assert_eq!(resolve_effective_token_budget(Some(500), 0, Some(120)), 120);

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
async fn planner_large_chaptered_rulebook_conflicting_exclusive_group_drops_atomically_across_all_slots()
 {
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
            requires_runtime_eval: false,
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
        requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&entry_a),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "大型六章规则手册。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&entry_b),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_b.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
        (
            "巨典规则书 · 攻城战体系 (part 1)",
            "SIEGE-P1-U01",
            vec!["攻城战"],
        ),
        (
            "巨典规则书 · 攻城战体系 (part 2)",
            "SIEGE-P2-U02",
            vec!["攻城战", "云梯架设"],
        ),
        (
            "巨典规则书 · 攻城战体系 (part 3)",
            "SIEGE-P3-U03",
            vec!["城墙耐久"],
        ),
        (
            "巨典规则书 · 攻城战体系 (part 4)",
            "SIEGE-P4-U04",
            vec!["投石机判定"],
        ),
        (
            "巨典规则书 · 攻城战体系 (part 5)",
            "SIEGE-P5-U05",
            vec!["破城冲车"],
        ),
        (
            "巨典规则书 · 攻城战体系 (part 6)",
            "SIEGE-P6-U06",
            vec!["攻城善后"],
        ),
        (
            "巨典规则书 · 航海贸易 (part 1)",
            "TRADE-P1-U07",
            vec!["攻城战", "航海贸易"],
        ),
        (
            "巨典规则书 · 航海贸易 (part 2)",
            "TRADE-P2-U08",
            vec!["港务税"],
        ),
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
            requires_runtime_eval: false,
        });
    }
    let total_tokens_901: usize = units_901.iter().map(|u| u.token_count).sum();
    assert!(
        total_tokens_901 > 1200,
        "fixture #901 must exceed 1200 tokens"
    );

    // Entry #902: large chaptered rulebook testing that an optional extra 3-part module is NOT
    // half-pulled when core (1) + selected module (3) = 4 units and 4 + 3 = 7 > cap (6).
    let specs_902: Vec<(&str, &str, Vec<&str>)> = vec![
        ("分章手册 · 核心总则", "M2-CORE-U00", vec!["分章手册"]),
        (
            "分章手册 · 潜行系统 (part 1)",
            "M2-STEALTH-P1",
            vec!["暗影潜行", "潜行系统"],
        ),
        (
            "分章手册 · 潜行系统 (part 2)",
            "M2-STEALTH-P2",
            vec!["阴影隐匿"],
        ),
        (
            "分章手册 · 潜行系统 (part 3)",
            "M2-STEALTH-P3",
            vec!["脱离追踪"],
        ),
        (
            "分章手册 · 警报系统 (part 1)",
            "M2-ALARM-P1",
            vec!["警报系统"],
        ),
        (
            "分章手册 · 警报系统 (part 2)",
            "M2-ALARM-P2",
            vec!["哨塔警钟"],
        ),
        (
            "分章手册 · 警报系统 (part 3)",
            "M2-ALARM-P3",
            vec!["戒严封锁"],
        ),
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
            requires_runtime_eval: false,
        });
    }
    let total_tokens_902: usize = units_902.iter().map(|u| u.token_count).sum();
    assert!(
        total_tokens_902 > 1200,
        "fixture #902 must exceed 1200 tokens"
    );

    let bundle_901 = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "模块原子规则书".to_string(),
            uid: 901,
            content_sha256: entry_901.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&entry_901),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "巨典规则书。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&entry_902),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "分章手册。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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

    // 2. When core (1) + selected module (3) + optional extra 3-part module exceeds the
    //    budget-scaled `speculative_extra_token_budget` (at budget=4000 -> cap=1000 < ~1400),
    //    the optional 3-part module must NOT be partially sliced even if its first part strongly
    //    matches the query; when budget scales up (budget=8000 -> cap=2000 >= ~1400), it is
    //    admitted atomically in full (all 3 parts u04..=u06, never half-pulled).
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
                token_budget: 4000,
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
        "optional 3-part extra module exceeding scaled speculative budget must NOT be half-pulled: {:?}",
        res_no_half_extra.brief.included_unit_ids
    );
    assert!(!res_no_half_extra.brief.text.contains("M2-ALARM-P1"));

    let res_scaled_full_extra = service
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
        .expect("scaled speculative budget full extra module plan succeeds");
    let expected_902_full: Vec<String> = (0..=6)
        .map(|idx| format!("模块原子规则书#902#u{idx:02}:mechanics"))
        .collect();
    assert_eq!(
        res_scaled_full_extra.brief.included_unit_ids, expected_902_full,
        "under generous budget=8000, scaled speculative_extra_token_budget admits the strongly matched 3-part extra module atomically in full: {:?}",
        res_scaled_full_extra.brief.included_unit_ids
    );
    assert!(
        res_scaled_full_extra.brief.text.contains("M2-ALARM-P1")
            && res_scaled_full_extra.brief.text.contains("M2-ALARM-P3")
    );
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
                input_fingerprint: compute_entry_compile_fingerprint(&entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: content.clone(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
    let sec_a1 =
        "## 附带秘境风物\n荒原东侧古老观测塔的季节性星象注记「COARSE-ENTITY-A-U01」。".to_string();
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
            input_fingerprint: compute_entry_compile_fingerprint(&entry_a),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星辰仪式混合条目。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&entry_b),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: entry_b.content.clone(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
async fn p2_01_planner_mixed_focus_atomic_group_degrades_peripheral_siblings_before_primary_verbatim()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Compact 3-unit mechanics entry (`<= 4` units, `<= 1200` raw tokens) where all 3 units are
    // compressed so auto-verbatim fetches all 3 (`has_verbatim == true` on all 3).
    // Even with an entry keyword (`星陨仪轨`), only u00 is explicitly selected & primary-focused,
    // while u01 and u02 are closure-pulled peripheral siblings with low direct lexical evidence.
    let blocks = [
        format!(
            "## 启阵总则\n{}\n核心条款：启阵时必须手持「PRIMARY-VERBATIM-U00」立于阵眼正北。",
            "【星陨仪轨启阵正文】详述祭坛方位、灵气导入节奏、阵眼校准与初始誓词的完整条文内容。"
                .repeat(4)
        ),
        format!(
            "## 灵压检定\n{}\n检定细则：每回合投掷2d6叠加共振值，触发「SIBLING-VERBATIM-U01」。",
            "【灵压共振检定正文】详述波动幅度、修正表阈值、双骰失衡与二次校核的完整条文内容。"
                .repeat(4)
        ),
        format!(
            "## 违约清算\n{}\n清算细则：擅自离席者立遭反噬，触发「SIBLING-VERBATIM-U02」。",
            "【违约反噬清算正文】详述中断惩罚、灵脉封锁时长、代价抵扣与解咒步骤的完整条文内容。"
                .repeat(4)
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
            requires_runtime_eval: false,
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
            input_fingerprint: compute_entry_compile_fingerprint(&entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星陨仪轨三段紧凑玩法规则。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
async fn p2_02_multi_facet_convergence_rejects_repeated_single_clue_distractor_in_favor_of_distinct_clues()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Distractor A (#920): `core` has NO query clue, while 6 multi-facet chunks ALL repeat ONE
    // single 2-char clue ("炎国"). Even without IDF downweighting (< 6 entries), per-unit
    // independent-clue convergence MUST grant ZERO bonus and NEVER co-promote `u00:core`.
    let distractor_a_facets = [
        (
            "core",
            "档案记录：青竹馆员。保管北境书库古籍名录，隐居墨林。",
            vec!["北境书库"],
        ),
        (
            "appearance",
            "服饰：身着炎国翰林青袍，佩戴炎国铜牌。",
            vec!["炎国"],
        ),
        (
            "history",
            "履历：常年驻守炎国京畿书馆整理炎国奏折。",
            vec!["炎国"],
        ),
        (
            "voice",
            "台词：总喜欢背诵炎国旧志中的炎国掌故。",
            vec!["炎国"],
        ),
        (
            "lore",
            "风物：熟知炎国南北水运与炎国粮仓分布。",
            vec!["炎国"],
        ),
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
            requires_runtime_eval: false,
        });
    }

    // Distractor B (#922): 6 chunks ALL repeating ONE 4-char clue ("炎国边防") which expands to
    // multiple n-grams (`union_terms.len() >= 2`), testing that greedy `independent_contributors`
    // still detects `independent_contributors == 1` and awards ZERO convergence bonus!
    let distractor_b_facets = [
        (
            "core",
            "档案记录：镇关校尉。驻守南岭烽燧，精通箭阵布防。",
            vec!["南岭烽燧"],
        ),
        (
            "appearance",
            "装束：披挂炎国边防玄甲，腰悬炎国边防令牌。",
            vec!["炎国边防"],
        ),
        (
            "history",
            "履历：曾统领炎国边防轻骑巡查炎国边防关隘。",
            vec!["炎国边防"],
        ),
        (
            "voice",
            "台词：开口必提炎国边防军纪与炎国边防操典。",
            vec!["炎国边防"],
        ),
        (
            "lore",
            "风物：记录炎国边防驿道与炎国边防烽火台。",
            vec!["炎国边防"],
        ),
        (
            "notes",
            "备注：撰写炎国边防月报与炎国边防粮饷册。",
            vec!["炎国边防"],
        ),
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
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
        });
    }

    let bundles = vec![
        CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: "收敛防伪书".to_string(),
                uid: 920,
                content_sha256: distractor_a_entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(&distractor_a_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: distractor_a_facets[0].1.to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                input_fingerprint: compute_entry_compile_fingerprint(&distractor_b_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: distractor_b_facets[0].1.to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
                input_fingerprint: compute_entry_compile_fingerprint(&target_entry),
                ir_version: WORLD_IR_VERSION,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: target_facets[0].1.to_string(),
                disambiguation_hints: Vec::new(),
                guarded_external_predicate: None,
                requires_runtime_eval: false,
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
async fn r2_p1_01_detail_question_never_bypasses_module_closure_to_half_pull_unselected_mechanics_module()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let core_block =
        "## 星港律典 · 核心总则\n星港律典总纲：港区实行分章管理制度，各模块按需生效「CORE-U00」。";
    let patrol_block = "## 星港律典 · 星盾巡逻\n星盾巡逻每日三班轮值，巡逻半径五十米，违规罚没三枚银币「PATROL-U01」。";
    let tax_p1 = format!(
        "## 星港律典 · 关税法典 (part 1)\n{}\n条文标记「UNSELECTED-TAX-P1」。",
        "商船入港须于日落前申报货单并按舱容比例缴纳常规关税与泊位维护费，延迟申报按日加收滞纳金。"
            .repeat(16)
    );
    let tax_p2 = format!(
        "## 星港律典 · 关税法典 (part 2)\n{}\n条文标记「UNSELECTED-TAX-P2」。",
        "大宗矿石与炼金原料须经港务验关司二次复核封签，未获封签货物一律暂扣于外港保税货栈待查。"
            .repeat(16)
    );
    let tax_p3 = format!(
        "## 星港律典 · 关税法典 (part 3)\n{}\n条文标记「UNSELECTED-TAX-P3」。",
        "私自改换舱单或隐匿违禁品者没收涉案货船并列入十年禁泊名录，船长与押运官连带追责。"
            .repeat(16)
    );

    let full_rulebook =
        format!("{core_block}\n\n{patrol_block}\n\n{tax_p1}\n\n{tax_p2}\n\n{tax_p3}");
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
            requires_runtime_eval: false,
        });
    }

    let total_tokens: usize = units.iter().map(|u| u.token_count).sum();
    assert!(units.len() > 4 && total_tokens > 1200);

    let bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "机制防绕过书".to_string(),
            uid: 930,
            content_sha256: entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: "星港律典大型分章规则书。".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            !res.brief
                .included_unit_ids
                .iter()
                .any(|id| id == unselected),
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
async fn r2_p1_02_detail_question_sibling_promotion_enforces_mutual_exclusivity_between_two_new_siblings()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let core_a = "角色档案：夜莺，驻守北塔的银发歌者。";
    let outfit_a = format!(
        "<礼服与配饰>\n{}\n裙摆内衬绣有精确暗记「OUTFIT-A-STAR-G」。\n</礼服与配饰>",
        "夜莺的晚宴银丝礼服采用深蓝天鹅绒剪裁，肩部缀有月光银链与星轨暗纹，走动时折射出柔和冷光。"
            .repeat(8)
    );
    let full_a = format!("{core_a}\n\n{outfit_a}");
    let entry_a = make_entry("礼服互斥书", 931, "夜莺", &["夜莺"], &full_a, false);

    let core_b = "角色档案：白鹭，驻守南岸的白袍画师。";
    let outfit_b = format!(
        "<礼服与配饰>\n{}\n袖口暗扣刻有冲突暗记「OUTFIT-B-MOON-G」。\n</礼服与配饰>",
        "白鹭的晚宴礼服以象牙白素缎裁制，腰际系有浅金丝带与云纹流苏，整体线条轻盈克制而典雅。"
            .repeat(8)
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
            input_fingerprint: compute_entry_compile_fingerprint(&entry_a),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: core_a.to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                trigger_intents: vec![
                    "银丝礼服".to_string(),
                    "夜莺礼服".to_string(),
                    "礼服".to_string(),
                ],
                byte_start: a_outfit_start,
                byte_end: a_outfit_end,
                token_count: a_outfit_tok,
                requires_runtime_eval: false,
            },
        ],
        triples: Vec::new(),
    };

    let bundle_b = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "礼服互斥书".to_string(),
            uid: 932,
            content_sha256: entry_b.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&entry_b),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LlmCompiled,
            core_card: core_b.to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
async fn r2_p2_01_stale_v1_persisted_ejs_ir_auto_invalidates_and_recompiles_without_source_change()
{
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let raw_content = "<% if (state.enabled) { %>\n雾宁代号鸦爪，隶属白银之城暗影分部，常驻旧钟楼三层情报室。\n<% } else { %>\n雾宁行踪隐秘，仅在雨夜现身货运码头。\n<% } %>";
    let entry = make_entry(
        "旧版缓存书",
        935,
        "雾宁",
        &["雾宁", "鸦爪"],
        raw_content,
        false,
    );
    const { assert!(WORLD_IR_VERSION >= 2) };

    // Pre-populate a stale v1 persisted IR record matching the unchanged source entry in every
    // other field (content_sha256, updated_at_ms <= compiled_at_ms, role, audience, manifest rev).
    let stale_v1_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "旧版缓存书".to_string(),
            uid: 935,
            content_sha256: entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&entry),
            ir_version: 1,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: raw_content.to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
        rec.requires_runtime_eval,
        "recompiled conditional EJS entry must be flagged requires_runtime_eval=true"
    );
    assert!(
        !rec.core_card.contains("<%") && !rec.core_card.contains("%>"),
        "recompiled core_card must strip EJS control boilerplate: {}",
        rec.core_card
    );
    assert!(
        rec.core_card
            .contains("[动态 EJS 模板：需运行时按当前状态求值]")
            && !(rec.core_card.contains("雾宁代号鸦爪") && rec.core_card.contains("雾宁行踪隐秘")),
        "recompiled v5 core_card must emit safe runtime marker without flattening contradictory branches: {}",
        rec.core_card
    );

    let persisted_units = compiler_repo
        .list_compiled_units(&["旧版缓存书".to_string()])
        .await
        .unwrap();
    assert!(!persisted_units.is_empty());
    for unit in &persisted_units {
        assert!(
            unit.requires_runtime_eval,
            "recompiled conditional EJS unit must be flagged requires_runtime_eval=true"
        );
        assert!(
            !unit.compact_text.contains("<%") && !unit.compact_text.contains("%>"),
            "recompiled unit compact_text must strip EJS control boilerplate: {}",
            unit.compact_text
        );
        assert!(
            !(unit.compact_text.contains("雾宁代号鸦爪")
                && unit.compact_text.contains("雾宁行踪隐秘")),
            "recompiled v5 unit compact_text must never concatenate contradictory EJS branches: {}",
            unit.compact_text
        );
    }

    assert!(
        !res.brief.text.contains("<%") && !res.brief.text.contains("%>"),
        "final <scene_brief> must contain no raw EJS control tags: {}",
        res.brief.text
    );
    assert!(
        !(res.brief.text.contains("雾宁代号鸦爪") && res.brief.text.contains("雾宁行踪隐秘")),
        "final <scene_brief> without runtime evaluator must never leak both contradictory branches: {}",
        res.brief.text
    );
    assert!(
        res.trace
            .blocked_guarded_predicates
            .iter()
            .any(|m| m.contains("旧版缓存书#935")
                && m.contains("unevaluated_dynamic_ejs_requires_runtime")),
        "unevaluated dynamic EJS unit must be recorded in blocked_guarded_predicates: {:?}",
        res.trace.blocked_guarded_predicates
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

    let global_compact_contract = make_entry(
        "通用全局规则书",
        10,
        "[强调]:全局输出规范",
        &[],
        "每楼必须维持全局时间线并附加全局紧凑尾注「GLOBAL_COMPACT_CONTRACT_MUST_PIN」。",
        true,
    );
    assert!(
        global_compact_contract.token_count <= 320,
        "fixture must keep global compact contract <= 320 tokens, got {}",
        global_compact_contract.token_count
    );
    let oversized_global_contract_body = format!(
        "每楼必须遵守超长全局排版与索引编纂手册规范「OVERSIZED_GLOBAL_CONTRACT_MUST_NOT_PIN」。{}",
        "超长全局条文细则：章节编号、注脚对齐、跨卷交叉索引、版本修订记录与归档校验均需遵循统一附录格式说明。".repeat(12)
    );
    let oversized_global_contract = make_entry(
        "通用全局规则书",
        12,
        "[强调]:超长全局输出手册",
        &[],
        &oversized_global_contract_body,
        true,
    );
    assert!(
        oversized_global_contract.token_count > 320 && oversized_global_contract.token_count <= 650,
        "fixture must keep oversized global contract as a single unit > 320 tokens, got {}",
        oversized_global_contract.token_count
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
        .put_book(
            "通用全局规则书",
            1,
            vec![global_compact_contract, oversized_global_contract],
        )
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
        local_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("通用全局规则书#10#")),
        "Compact Global turn_contract (<= 320 tokens) must be auto-pinned under vNext.7: {:?}",
        local_res.brief.included_unit_ids
    );
    assert!(
        local_res.brief.text.contains("PIN_USER_ANCHOR")
            && local_res.brief.text.contains("PIN_STATUS_BAR_FOOTER")
            && local_res
                .brief
                .text
                .contains("GLOBAL_COMPACT_CONTRACT_MUST_PIN"),
        "pinned local & compact global turn contracts must survive in <scene_brief>: {}",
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
            .any(|id| id.starts_with("通用全局规则书#12#") || id.starts_with("人外nsfw#")),
        "Oversized Global turn_contract (> 320 tokens) and NSFW constant entries must NEVER be auto-pinned: {:?}",
        local_res.brief.included_unit_ids
    );
    assert!(
        !local_res
            .brief
            .text
            .contains("OVERSIZED_GLOBAL_CONTRACT_MUST_NOT_PIN")
            && !local_res.brief.text.contains("GLOBAL_NSFW_MUST_NOT_PIN"),
        "Oversized Global contracts / NSFW entries must not leak into <scene_brief>: {}",
        local_res.brief.text
    );

    // 2. Even if an LLM Reconstructor drops all skills and attempts to swallow them into
    //    `synthesized_craft_and_rules`, Rust auto-pins local & compact global turn contracts.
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
                .any(|id| id.starts_with("魔龙角色书#2#"))
            && llm_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("通用全局规则书#10#")),
        "LLM Reconstructor must never drop pinned local or compact global turn contracts: {:?}",
        llm_res.brief.included_unit_ids
    );
    assert!(
        llm_res.brief.text.contains("PIN_USER_ANCHOR")
            && llm_res.brief.text.contains("PIN_STATUS_BAR_FOOTER")
            && llm_res
                .brief
                .text
                .contains("GLOBAL_COMPACT_CONTRACT_MUST_PIN"),
        "turn contracts must resist brevity synthesis and keep verbatim status bar: {}",
        llm_res.brief.text
    );
    assert!(
        !llm_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("通用全局规则书#12#") || id.starts_with("人外nsfw#")),
        "Oversized Global contracts & NSFW entries must remain unpinned on LLM path too: {:?}",
        llm_res.brief.included_unit_ids
    );
    assert!(
        !llm_res
            .brief
            .text
            .contains("OVERSIZED_GLOBAL_CONTRACT_MUST_NOT_PIN")
            && !llm_res.brief.text.contains("GLOBAL_NSFW_MUST_NOT_PIN"),
        "Oversized Global contracts & NSFW entries must not leak on LLM path: {}",
        llm_res.brief.text
    );
}

#[tokio::test]
async fn planner_sensual_turn_co_activates_same_book_sensory_charter_and_module_while_blocking_competing_book()
 {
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
async fn planner_explicit_inclusion_group_on_sensory_entries_still_enforces_entry_level_exclusivity()
 {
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
        units
            .iter()
            .all(|u| u.exclusive_group == "custom:foot_tone"),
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
        llm_omit_chat_res
            .brief
            .text
            .contains("CHAT_CONTRACT_Z_WINS")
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
        .put_book("气味描写引擎鞋袜百科版v7.5", 1, vec![charter, module_scent])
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
        .put_book("显式同名感官互斥书", 1, vec![charter_entry, mod_a, mod_b])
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
    use super::planner::{TurnContinuityMode, build_query_signals, detect_turn_continuity_mode};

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
    use super::planner::{TurnContinuityMode, build_query_signals, detect_turn_continuity_mode};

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
            vec![
                glove_charter.clone(),
                mundane_sensory.clone(),
                half_finger_glove.clone(),
            ],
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

    let silverash_core =
        "银灰是喀兰贸易董事长，冷静深沉，习惯以大局谋划谢拉格的未来「CHAR_SA_CORE」。";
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
            input_fingerprint: compute_entry_compile_fingerprint(&sa_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: silverash_core.to_string(),
            disambiguation_hints: vec!["喀兰贸易".to_string(), "谢拉格".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
            },
        ],
        triples: Vec::new(),
    }];

    // Two characters sharing an explicit `exclusive_group` on their `core` identity cards:
    // Character A (`uid = 20`) claims `party:vanguard_leader`; Character B (`uid = 21`) has
    // `u01:abilities` selected without conflict, while its `u00:core` conflicts on the group.
    let vanguard_a_core = "德克萨斯是企鹅物流先锋干员，沉默干练「CHAR_TEX_CORE」。";
    let vanguard_a_entry = make_entry(
        "方舟人物",
        20,
        "德克萨斯",
        &["德克萨斯"],
        vanguard_a_core,
        false,
    );
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "方舟人物".to_string(),
            uid: 20,
            content_sha256: vanguard_a_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&vanguard_a_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: vanguard_a_core.to_string(),
            disambiguation_hints: vec!["企鹅物流".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
        }],
        triples: Vec::new(),
    });

    let vanguard_b_core = "推进之王是维多利亚格拉斯哥帮首领，冷静沉稳「CHAR_SIEGE_CORE」。";
    let vanguard_b_abilities =
        "【战斗技能】跃空锤：跃起以战锤重击前方敌人「CHAR_SIEGE_ABILITIES」。";
    let vanguard_b_full = format!("{vanguard_b_core}\n\n{vanguard_b_abilities}");
    let vanguard_b_entry = make_entry(
        "方舟人物",
        21,
        "推进之王",
        &["推进之王"],
        &vanguard_b_full,
        false,
    );
    let vb_core_start = vanguard_b_full.find(vanguard_b_core).unwrap();
    let vb_core_end = vb_core_start + vanguard_b_core.len();
    let vb_ab_start = vanguard_b_full.find(vanguard_b_abilities).unwrap();
    let vb_ab_end = vb_ab_start + vanguard_b_abilities.len();
    bundles.push(CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "方舟人物".to_string(),
            uid: 21,
            content_sha256: vanguard_b_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&vanguard_b_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: vanguard_b_core.to_string(),
            disambiguation_hints: vec!["格拉斯哥帮".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
        .put_book("复合键测试书", 1, vec![entry_compound, entry_multi_sep])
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
    use super::planner::{TurnContinuityMode, build_query_signals, detect_turn_continuity_mode};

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
    let followup =
        "继续，别停，再多细腻刻画一下刚才她脚边织物与气息的细节，以及她现在的神情和反应。";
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
    let mundane_prompt = "她弯腰捡起掉在桌下的手套。";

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
        strip_negated_dismissal_clauses,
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
    wi_repo.put_book("罗德岛日常", 1, vec![meeting_fact]).await;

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
        !turn3_no_assist_sig.recent_scan_lower.contains("触手")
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
            input_fingerprint: compute_entry_compile_fingerprint(&entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "拉菲核心简卡".to_string(),
            disambiguation_hints: vec!["白鹰".to_string(), "兔女郎".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
                requires_runtime_eval: false,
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
    use super::planner::{TurnContinuityMode, detect_turn_continuity_mode};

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
        strip_negated_dismissal_clauses,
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
        turn1b_signals.active_user_text.is_empty()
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
        res.trace
            .rejected_false_positives
            .iter()
            .any(|(id, reason)| {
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
    let contract_entry = make_entry("契约规范书", 1, "每回合输出契约", &[], &contract_raw, true);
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

    let contract_compact =
        "每回合保持角色锚定与状态栏规范「CODEX_R2_P202_CONTRACT_COMPACT_ONLY」。";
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
            input_fingerprint: compute_entry_compile_fingerprint(&contract_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::ProceduralSkill,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "每回合强制输出契约".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
        }],
        triples: Vec::new(),
    };

    let outfit_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "契约规范书".to_string(),
            uid: 2,
            content_sha256: outfit_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&outfit_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "圣路易斯礼服档案".to_string(),
            disambiguation_hints: vec!["晚礼服".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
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
            requires_runtime_eval: false,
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
            !slate_ids.contains(&contract_id_a),
            "pinned non-Global turn_contract is deterministically routed to <mandatory_constraints> and omitted from Reconstructor prompt: {slate_ids:?}"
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
        res_a
            .brief
            .text
            .contains("CODEX_R2_P202_CONTRACT_COMPACT_ONLY")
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

// ============================================================================
// IR v5 Architectural Upgrade Regression Tests
// ============================================================================

#[tokio::test]
async fn v5_selective_secondary_keys_block_when_missing_and_admit_when_present() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut lockpick = make_entry(
        "职业技能书",
        1,
        "盗贼专属开锁术",
        &["开锁术"],
        "使用万能撬锁工具与开锁术可以无声破解王室秘库双层机关锁「SELECTIVE_LOCKPICK_SECRET」。",
        false,
    );
    lockpick.selective = true;
    lockpick.selective_logic = SelectiveLogic::AndAny;
    lockpick.secondary_keys = vec!["盗贼".to_string()];
    refresh_entry_derived_fields(&mut lockpick, false);

    let decoy = make_entry(
        "职业技能书",
        2,
        "王室秘库守卫",
        &["王室秘库"],
        "王室秘库由重甲近卫轮班看守。",
        false,
    );
    wi_repo
        .put_book("职业技能书", 1, vec![lockpick, decoy])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // 1. Primary key ("开锁术") + body FTS phrase ("万能撬锁工具") present, secondary key ("盗贼")
    //    MISSING: NEITHER ExactKey NOR FTS may bypass the `selective` secondary key gate.
    let missing_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "职业技能书".to_string())],
                user_input: "我拿出万能撬锁工具尝试施展开锁术打开王室秘库。".to_string(),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("selective-blocked plan succeeds");

    assert!(
        !missing_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("职业技能书#1#")),
        "entry with selective=true must be blocked across ExactKey & FTS when secondary key is missing: {:?}",
        missing_res.brief.included_unit_ids
    );
    assert!(
        !missing_res.brief.text.contains("SELECTIVE_LOCKPICK_SECRET"),
        "blocked selective entry content must not leak into <scene_brief>: {}",
        missing_res.brief.text
    );
    assert!(
        !missing_res
            .admitted_entry_keys
            .contains(&("职业技能书".to_string(), 1)),
        "blocked entry must not appear in admitted_entry_keys: {:?}",
        missing_res.admitted_entry_keys
    );

    // 2. Both primary ("开锁术") and secondary ("盗贼") present: cleanly admitted!
    let present_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "职业技能书".to_string())],
                user_input: "作为熟练的盗贼，我施展开锁术破解王室秘库。".to_string(),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("selective-admitted plan succeeds");

    assert!(
        present_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("职业技能书#1#")),
        "entry with selective=true must be admitted once secondary key is present: {:?}",
        present_res.brief.included_unit_ids
    );
    assert!(
        present_res.brief.text.contains("SELECTIVE_LOCKPICK_SECRET"),
        "admitted selective entry content must appear in <scene_brief>: {}",
        present_res.brief.text
    );
    assert!(
        present_res
            .admitted_entry_keys
            .contains(&("职业技能书".to_string(), 1)),
        "admitted entry must appear in admitted_entry_keys: {:?}",
        present_res.admitted_entry_keys
    );
}

#[tokio::test]
async fn v5_regex_key_matches_and_activates_entry() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let regex_door = make_entry(
        "迷宫机关书",
        1,
        "三道封印门机关",
        &["/第[一二三]道门/"],
        "青铜密室的机关暗门需要逆时针旋转三圈才能解除封印「REGEX_DOOR_ACTIVATED」。",
        false,
    );
    let broad_regex = make_entry(
        "迷宫机关书",
        2,
        "宽泛通配干扰项",
        &["/.*/"],
        "不应由通配正则自动激活的无关词条「BROAD_REGEX_NOISE」。",
        false,
    );
    wi_repo
        .put_book("迷宫机关书", 1, vec![regex_door, broad_regex])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "迷宫机关书".to_string())],
                user_input: "我们穿过走廊来到第二道门前，仔细端详青铜锁芯。".to_string(),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("regex key plan succeeds");

    assert!(
        res.brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("迷宫机关书#1#")),
        "specific /第[一二三]道门/ regex key must activate on '第二道门': {:?}",
        res.brief.included_unit_ids
    );
    assert!(
        res.brief.text.contains("REGEX_DOOR_ACTIVATED"),
        "<scene_brief> must include regex-matched entry content: {}",
        res.brief.text
    );
    assert!(
        res.admitted_entry_keys
            .contains(&("迷宫机关书".to_string(), 1)),
        "admitted_entry_keys must include regex-activated entry: {:?}",
        res.admitted_entry_keys
    );
    assert!(
        !res.brief.text.contains("BROAD_REGEX_NOISE"),
        "trivially broad /.*/ regex must remain quarantined and not leak: {}",
        res.brief.text
    );
}

struct MockDoorEjsEvaluator {
    door_open: Option<bool>,
    calls: AtomicUsize,
}

#[async_trait]
impl WorldEntryRuntimeEvaluator for MockDoorEjsEvaluator {
    async fn evaluate_entry(&self, _entry: &WorldEntry) -> Result<String, ApplicationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(match self.door_open {
            Some(true) => "银门已开启，可以通过。".to_string(),
            Some(false) => "银门紧闭，禁止通过。".to_string(),
            None => "   ".to_string(),
        })
    }
}

#[tokio::test]
async fn v5_dynamic_ejs_never_leaks_both_branches_without_runtime_and_evaluates_single_branch_with_evaluator()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let ejs_content = format!(
        "<% if (getvar('door_open')) {{ %>银门已开启，可以通过。{}<% }} else {{ %>银门紧闭，禁止通过。{}<% }} %>",
        "银门后方是通往月光圣殿的白玉阶梯，沿途铭刻着古代星图。".repeat(6),
        "银门表面覆满寒霜与封印锁链，任何强行靠近者都会被斥退。".repeat(6),
    );
    let door_entry = make_entry("古老神殿", 1, "银门状态", &["银门"], &ejs_content, false);
    wi_repo.put_book("古老神殿", 1, vec![door_entry]).await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());

    // 0. Even if offline LLM enrichment tries to overwrite `compact_text` with BOTH contradictory
    //    branches, `offline_compiler` MUST preserve `requires_runtime_eval` and refuse to overwrite.
    let bad_flatten_llm = MockCompilerLlm::new(|req| {
        let parsed: Value = serde_json::from_str(&req.user_prompt).unwrap();
        let patches: Vec<Value> = parsed["units"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| {
                json!({
                    "unit_id": u["unit_id"],
                    "title": u["title"],
                    "compact_text": "银门已开启，可以通过。银门紧闭，禁止通过。"
                })
            })
            .collect();
        Ok(CompilerLlmResponse {
            text: json!({
                "core_card": "银门已开启且银门紧闭。",
                "disambiguation_hints": ["月光圣殿"],
                "units": patches,
                "triples": []
            })
            .to_string(),
            prompt_tokens: 150,
            completion_tokens: 60,
        })
    });
    service
        .compile_books(
            &["古老神殿".to_string()],
            &CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 2,
                ..Default::default()
            },
            Some(&bad_flatten_llm),
        )
        .await
        .expect("LLM compile succeeds");

    let persisted_units = compiler_repo
        .list_compiled_units(&["古老神殿".to_string()])
        .await
        .unwrap();
    assert!(!persisted_units.is_empty());
    for u in &persisted_units {
        assert!(u.requires_runtime_eval);
        assert!(
            !(u.compact_text.contains("银门已开启") && u.compact_text.contains("银门紧闭")),
            "LLM enrichment must never overwrite dynamic-EJS compact_text with both branches: {}",
            u.compact_text
        );
    }

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "古老神殿".to_string())],
        user_input: "我们来到银门前，观察现在能否通过。".to_string(),
        ..Default::default()
    };

    // 1. Without runtime evaluator: strictly blocked, 0 contradictory branches leaked.
    let no_rt = service
        .plan_world_context(&req, None)
        .await
        .expect("plan without evaluator succeeds");
    assert!(
        !no_rt.brief.text.contains("银门已开启")
            && !no_rt.brief.text.contains("银门紧闭")
            && !no_rt.brief.text.contains("<%"),
        "without runtime evaluator, neither branch nor raw EJS may leak: {}",
        no_rt.brief.text
    );
    assert!(
        no_rt.admitted_entry_keys.is_empty(),
        "unevaluated dynamic EJS entry must not be admitted: {:?}",
        no_rt.admitted_entry_keys
    );
    assert!(
        no_rt.trace.blocked_guarded_predicates.iter().any(|b| {
            b.contains("古老神殿#1") && b.contains("unevaluated_dynamic_ejs_requires_runtime")
        }),
        "expected unevaluated_dynamic_ejs_requires_runtime block record: {:?}",
        no_rt.trace.blocked_guarded_predicates
    );

    // 2. With mock evaluator (`door_open = true`): ONLY "银门已开启，可以通过。" injected.
    let open_eval = MockDoorEjsEvaluator {
        door_open: Some(true),
        calls: AtomicUsize::new(0),
    };
    let open_res = service
        .plan_world_context_with_evaluator(&req, None, Some(&open_eval))
        .await
        .expect("plan with door_open=true succeeds");
    assert_eq!(open_eval.calls.load(Ordering::SeqCst), 1);
    assert!(
        open_res.brief.text.contains("银门已开启，可以通过。")
            && !open_res.brief.text.contains("银门紧闭")
            && !open_res.brief.text.contains("<%"),
        "door_open=true must inject ONLY the open branch: {}",
        open_res.brief.text
    );
    assert_eq!(
        open_res.admitted_entry_keys,
        vec![("古老神殿".to_string(), 1)]
    );

    // 3. With mock evaluator (`door_open = false`): ONLY "银门紧闭，禁止通过。" injected.
    let closed_eval = MockDoorEjsEvaluator {
        door_open: Some(false),
        calls: AtomicUsize::new(0),
    };
    let closed_res = service
        .plan_world_context_with_evaluator(&req, None, Some(&closed_eval))
        .await
        .expect("plan with door_open=false succeeds");
    assert_eq!(closed_eval.calls.load(Ordering::SeqCst), 1);
    assert!(
        closed_res.brief.text.contains("银门紧闭，禁止通过。")
            && !closed_res.brief.text.contains("银门已开启")
            && !closed_res.brief.text.contains("<%"),
        "door_open=false must inject ONLY the closed branch: {}",
        closed_res.brief.text
    );

    // 4. Empty evaluation output: dropped cleanly with diagnostic log.
    let empty_eval = MockDoorEjsEvaluator {
        door_open: None,
        calls: AtomicUsize::new(0),
    };
    let empty_res = service
        .plan_world_context_with_evaluator(&req, None, Some(&empty_eval))
        .await
        .expect("plan with empty evaluation succeeds");
    assert!(
        empty_res.brief.text.is_empty(),
        "empty dynamic EJS evaluation must drop unit completely: {}",
        empty_res.brief.text
    );
    assert!(
        empty_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("planner dynamic_ejs_evaluated_empty:")),
        "expected dynamic_ejs_evaluated_empty diagnostic: {:?}",
        empty_res.trace.diagnostics
    );

    // 5. Pre-evaluated entry bypasses evaluator cleanly while injecting only the evaluated branch.
    let mut pre_eval_req = req.clone();
    pre_eval_req.pre_evaluated_entries.insert(
        ("古老神殿".to_string(), 1),
        "银门已开启，可以通过。".to_string(),
    );
    let pre_res = service
        .plan_world_context(&pre_eval_req, None)
        .await
        .expect("pre_evaluated_entries plan succeeds");
    assert!(
        pre_res.brief.text.contains("银门已开启，可以通过。")
            && !pre_res.brief.text.contains("银门紧闭"),
        "pre_evaluated_entries must inject ONLY the supplied evaluation: {}",
        pre_res.brief.text
    );
}

#[tokio::test]
async fn v5_same_millisecond_metadata_and_clear_inclusion_group_invalidates_ir_cache() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());

    let mut entry = make_entry(
        "同毫秒指纹书",
        1,
        "旧标题：星辰法师",
        &["旧关键词"],
        "掌握星轨推演与秘银结界术的宫廷大法师。",
        false,
    );
    entry.inclusion_group = "mage_group".to_string();
    refresh_entry_derived_fields(&mut entry, false);

    wi_repo
        .put_book("同毫秒指纹书", 1, vec![entry.clone()])
        .await;

    let first = service
        .compile_books(
            &["同毫秒指纹书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("initial compile succeeds");
    assert_eq!(first.entries_compiled_local, 1);

    let initial_rec = compiler_repo
        .list_compiled_entries(&["同毫秒指纹书".to_string()])
        .await
        .unwrap()
        .pop()
        .expect("compiled entry present");
    let compiled_at_ms = initial_rec.compiled_at_ms;
    let initial_units = compiler_repo
        .list_compiled_units(&["同毫秒指纹书".to_string()])
        .await
        .unwrap();
    assert_eq!(initial_units.len(), 1);
    assert_eq!(initial_units[0].exclusive_group, "mage_group");
    assert!(initial_units[0].title.contains("旧标题"));

    // Mutate comment, keys, and CLEAR inclusion_group to "" with IDENTICAL `updated_at_ms == compiled_at_ms`
    // and IDENTICAL content / content_sha256.
    entry.comment = "新标题：白塔贤者".to_string();
    entry.keys = vec!["白塔贤者".to_string()];
    entry.inclusion_group.clear();
    entry.updated_at_ms = compiled_at_ms;
    wi_repo
        .put_book("同毫秒指纹书", 2, vec![entry.clone()])
        .await;

    let second = service
        .compile_books(
            &["同毫秒指纹书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("same-ms metadata recompile succeeds");
    assert_eq!(
        second.entries_skipped_cached, 0,
        "input_fingerprint mismatch must invalidate IR cache even when updated_at_ms == compiled_at_ms"
    );
    assert_eq!(second.entries_compiled_local, 1);

    let updated_units = compiler_repo
        .list_compiled_units(&["同毫秒指纹书".to_string()])
        .await
        .unwrap();
    assert_eq!(updated_units.len(), 1);
    assert!(
        updated_units[0].title.contains("新标题：白塔贤者"),
        "recompiled unit title must reflect updated comment: {}",
        updated_units[0].title
    );
    assert_eq!(
        updated_units[0].exclusive_group, "",
        "clearing inclusion_group to empty string must clear exclusive_group on recompile"
    );

    // Repeating compile with no changes hits fresh fingerprint cache cleanly.
    let third = service
        .compile_books(
            &["同毫秒指纹书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("unchanged recompile hits cache");
    assert_eq!(third.entries_skipped_cached, 1);
    assert_eq!(third.entries_compiled_local, 0);
}

#[tokio::test]
async fn v5_tiny_available_context_budget_100_hard_caps_ceiling_and_brief_tokens() {
    use super::planner::resolve_effective_token_budget;

    assert_eq!(resolve_effective_token_budget(None, 0, Some(100)), 30);
    assert_eq!(resolve_effective_token_budget(None, 500, Some(100)), 100);
    assert_eq!(resolve_effective_token_budget(None, 60, Some(100)), 60);
    assert_eq!(resolve_effective_token_budget(None, 0, Some(0)), 0);
    assert_eq!(resolve_effective_token_budget(None, 500, Some(0)), 0);
    assert_eq!(resolve_effective_token_budget(Some(0), 0, Some(100)), 0);
    assert_eq!(resolve_effective_token_budget(Some(80), 500, Some(100)), 80);

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let verbose_lore = format!(
        "阿米娅是罗德岛公开领袖，掌握高阶源石技艺并佩戴十枚抑制戒指。{}",
        "她在泰拉各地奔走协调医疗救援与矿石病研究，承担着沉重的责任与同伴的信任。".repeat(25)
    );
    let amiya = make_entry("微预算书", 1, "阿米娅", &["阿米娅"], &verbose_lore, false);
    wi_repo.put_book("微预算书", 1, vec![amiya]).await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    let tiny_100 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "微预算书".to_string())],
                user_input: "阿米娅今天在舰桥上有什么安排？".to_string(),
                token_budget: 0,
                available_context_tokens: Some(100),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("tiny 100-token context plan succeeds");

    assert!(
        tiny_100.trace.effective_token_ceiling <= 100,
        "effective_token_ceiling must be <= 100, got {}",
        tiny_100.trace.effective_token_ceiling
    );
    assert!(
        tiny_100.brief.estimated_tokens <= 100,
        "brief.estimated_tokens must be strictly <= 100, got {}",
        tiny_100.brief.estimated_tokens
    );
    assert!(
        tiny_100.trace.brief_tokens <= 100,
        "trace.brief_tokens must be strictly <= 100, got {}",
        tiny_100.trace.brief_tokens
    );

    let zero_ctx = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "微预算书".to_string())],
                user_input: "阿米娅今天在舰桥上有什么安排？".to_string(),
                token_budget: 500,
                available_context_tokens: Some(0),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("zero context plan succeeds");
    assert_eq!(zero_ctx.trace.effective_token_ceiling, 0);
    assert_eq!(zero_ctx.brief.estimated_tokens, 0);
    assert!(zero_ctx.brief.text.is_empty());
}

#[derive(Default)]
struct CountingIndexedWorldInfoRepo {
    inner: InMemoryWorldInfoRepo,
    list_entries_calls: AtomicUsize,
    list_entries_for_books_calls: AtomicUsize,
    list_entry_headers_for_books_calls: AtomicUsize,
    get_entries_by_keys_calls: AtomicUsize,
    fetched_entry_keys: Mutex<Vec<(String, i64)>>,
}

impl CountingIndexedWorldInfoRepo {
    fn reset_counts(&self) {
        self.list_entries_calls.store(0, Ordering::SeqCst);
        self.list_entries_for_books_calls.store(0, Ordering::SeqCst);
        self.list_entry_headers_for_books_calls
            .store(0, Ordering::SeqCst);
        self.get_entries_by_keys_calls.store(0, Ordering::SeqCst);
        if let Ok(mut guard) = self.fetched_entry_keys.try_lock() {
            guard.clear();
        }
    }
}

#[async_trait]
impl WorldInfoRepository for CountingIndexedWorldInfoRepo {
    async fn read_world_info_json(&self, name: &str) -> Result<Option<Vec<u8>>, DomainError> {
        self.inner.read_world_info_json(name).await
    }
    async fn write_world_info_json(&self, name: &str, json: Vec<u8>) -> Result<(), DomainError> {
        self.inner.write_world_info_json(name, json).await
    }
    async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
        self.inner.begin_commit().await
    }
    async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError> {
        self.inner.append_commit(session_id, offset, bytes).await
    }
    async fn finish_commit(&self, session_id: &str, expected_size: u64) -> Result<(), DomainError> {
        self.inner.finish_commit(session_id, expected_size).await
    }
    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError> {
        self.inner.abort_commit(session_id).await
    }
    async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
        self.inner.delete_world_info(name).await
    }
    async fn import_world_info(
        &self,
        file_path: &Path,
        original_filename: &str,
        converted_data: Option<&str>,
    ) -> Result<String, DomainError> {
        self.inner
            .import_world_info(file_path, original_filename, converted_data)
            .await
    }
    async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
        self.inner.list_world_names().await
    }
    async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
        self.inner.list_world_info().await
    }
    async fn get_world_book_meta(&self, name: &str) -> Result<Option<WorldBookMeta>, DomainError> {
        self.inner.get_world_book_meta(name).await
    }
    async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
        self.inner.list_world_books_meta().await
    }
    async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
        self.list_entries_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.list_entries(book_name).await
    }
    async fn list_entries_for_books(
        &self,
        book_names: &[String],
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.list_entries_for_books_calls
            .fetch_add(1, Ordering::SeqCst);
        self.inner.list_entries_for_books(book_names).await
    }
    async fn list_entry_headers_for_books(
        &self,
        book_names: &[String],
    ) -> Result<Vec<WorldEntryHeader>, DomainError> {
        self.list_entry_headers_for_books_calls
            .fetch_add(1, Ordering::SeqCst);
        let books = self.inner.books.lock().await;
        let mut out = Vec::new();
        let mut seen = HashSet::<&str>::new();
        for name in book_names {
            if !name.is_empty()
                && seen.insert(name.as_str())
                && let Some((_, entries)) = books.get(name)
            {
                out.extend(entries.iter().map(WorldEntryHeader::from_entry));
            }
        }
        Ok(out)
    }
    async fn get_entry(
        &self,
        book_name: &str,
        uid: i64,
    ) -> Result<Option<WorldEntry>, DomainError> {
        self.inner.get_entry(book_name, uid).await
    }
    async fn get_entries_by_keys(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.get_entries_by_keys_calls
            .fetch_add(1, Ordering::SeqCst);
        self.fetched_entry_keys
            .lock()
            .await
            .extend(keys.iter().cloned());
        let books = self.inner.books.lock().await;
        let mut seen = HashSet::<(&str, i64)>::new();
        let mut out = Vec::new();
        for (book_name, uid) in keys {
            if !book_name.is_empty()
                && seen.insert((book_name.as_str(), *uid))
                && let Some((_, entries)) = books.get(book_name)
                && let Some(entry) = entries.iter().find(|e| e.uid == *uid)
            {
                out.push(entry.clone());
            }
        }
        Ok(out)
    }
    async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, DomainError> {
        self.inner.upsert_entry(book_name, entry).await
    }
    async fn upsert_entries_batch(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.inner.upsert_entries_batch(book_name, entries).await
    }
    async fn replace_book_entries(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        mode: WorldBookReplaceMode,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.inner
            .replace_book_entries(book_name, entries, mode)
            .await
    }
    async fn delete_entries(&self, book_name: &str, uids: &[i64]) -> Result<usize, DomainError> {
        self.inner.delete_entries(book_name, uids).await
    }
    async fn update_entry_l1(
        &self,
        book_name: &str,
        uid: i64,
        l1_card: String,
        l1_source: WorldEntryL1Source,
        l1_content_sha256: String,
    ) -> Result<WorldEntry, DomainError> {
        self.inner
            .update_entry_l1(book_name, uid, l1_card, l1_source, l1_content_sha256)
            .await
    }
    async fn search_entries_fts(
        &self,
        query: &str,
        book_names: Option<&[String]>,
        include_disabled: bool,
        limit: usize,
    ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
        self.inner
            .search_entries_fts(query, book_names, include_disabled, limit)
            .await
    }
    async fn export_world_info_png(
        &self,
        name: &str,
        base_png: Option<&[u8]>,
    ) -> Result<Vec<u8>, DomainError> {
        self.inner.export_world_info_png(name, base_png).await
    }
}

#[derive(Default)]
struct CountingIndexedWorldCompilerRepo {
    inner: InMemoryWorldCompilerRepo,
    list_compiled_entries_calls: AtomicUsize,
    list_compiled_units_calls: AtomicUsize,
    list_compiled_triples_calls: AtomicUsize,
    check_books_ir_summary_calls: AtomicUsize,
    count_compiled_units_for_books_calls: AtomicUsize,
    list_compiled_entries_for_keys_calls: AtomicUsize,
    list_compiled_units_for_entries_calls: AtomicUsize,
    list_compiled_units_by_slots_calls: AtomicUsize,
    list_compiled_triples_for_entries_calls: AtomicUsize,
    list_compiled_triples_for_entities_calls: AtomicUsize,
}

impl CountingIndexedWorldCompilerRepo {
    fn reset_counts(&self) {
        self.list_compiled_entries_calls.store(0, Ordering::SeqCst);
        self.list_compiled_units_calls.store(0, Ordering::SeqCst);
        self.list_compiled_triples_calls.store(0, Ordering::SeqCst);
        self.check_books_ir_summary_calls.store(0, Ordering::SeqCst);
        self.count_compiled_units_for_books_calls
            .store(0, Ordering::SeqCst);
        self.list_compiled_entries_for_keys_calls
            .store(0, Ordering::SeqCst);
        self.list_compiled_units_for_entries_calls
            .store(0, Ordering::SeqCst);
        self.list_compiled_units_by_slots_calls
            .store(0, Ordering::SeqCst);
        self.list_compiled_triples_for_entries_calls
            .store(0, Ordering::SeqCst);
        self.list_compiled_triples_for_entities_calls
            .store(0, Ordering::SeqCst);
    }
}

#[async_trait]
impl WorldCompilerRepository for CountingIndexedWorldCompilerRepo {
    async fn list_compiled_entries(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        self.list_compiled_entries_calls
            .fetch_add(1, Ordering::SeqCst);
        self.inner.list_compiled_entries(book_names).await
    }
    async fn list_compiled_units(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        self.list_compiled_units_calls
            .fetch_add(1, Ordering::SeqCst);
        self.inner.list_compiled_units(book_names).await
    }
    async fn get_compiled_unit(&self, unit_id: &str) -> Result<Option<CompiledUnit>, DomainError> {
        self.inner.get_compiled_unit(unit_id).await
    }
    async fn list_compiled_triples(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        self.list_compiled_triples_calls
            .fetch_add(1, Ordering::SeqCst);
        self.inner.list_compiled_triples(book_names).await
    }
    async fn list_book_manifests(
        &self,
        book_names: &[String],
    ) -> Result<Vec<CompiledBookManifest>, DomainError> {
        self.inner.list_book_manifests(book_names).await
    }
    async fn upsert_compiled_entry_bundle(
        &self,
        bundle: CompiledEntryBundle,
    ) -> Result<(), DomainError> {
        self.inner.upsert_compiled_entry_bundle(bundle).await
    }
    async fn upsert_compiled_book_bundles(
        &self,
        bundles: Vec<CompiledEntryBundle>,
        manifest: Option<CompiledBookManifest>,
    ) -> Result<(), DomainError> {
        self.inner
            .upsert_compiled_book_bundles(bundles, manifest)
            .await
    }
    async fn prune_stale_book_ir(
        &self,
        book_name: &str,
        live_entries: &[(i64, String)],
    ) -> Result<usize, DomainError> {
        self.inner
            .prune_stale_book_ir(book_name, live_entries)
            .await
    }
    async fn publish_compiled_book_snapshot(
        &self,
        book_name: &str,
        expected_book_revision: Option<i64>,
        live_entries: &[(i64, String)],
        bundles: Vec<CompiledEntryBundle>,
        manifest: BookManifestUpdate,
    ) -> Result<usize, DomainError> {
        self.inner
            .publish_compiled_book_snapshot(
                book_name,
                expected_book_revision,
                live_entries,
                bundles,
                manifest,
            )
            .await
    }
    async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
        self.inner.delete_book_ir(book_name).await
    }
    async fn search_units_fts(
        &self,
        query: &str,
        book_names: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
        self.inner.search_units_fts(query, book_names, limit).await
    }
    async fn check_books_ir_summary(
        &self,
        book_names: &[String],
    ) -> Result<Vec<BookIrFreshnessSummary>, DomainError> {
        self.check_books_ir_summary_calls
            .fetch_add(1, Ordering::SeqCst);
        let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        let entries = self.inner.entries.lock().await;
        let mut grouped = BTreeMap::<String, (usize, u32, u32)>::new();
        for rec in entries.values() {
            if !allowed.contains(rec.book_name.as_str()) {
                continue;
            }
            grouped
                .entry(rec.book_name.clone())
                .and_modify(|(cnt, min_v, max_v)| {
                    *cnt += 1;
                    *min_v = (*min_v).min(rec.ir_version);
                    *max_v = (*max_v).max(rec.ir_version);
                })
                .or_insert((1, rec.ir_version, rec.ir_version));
        }
        Ok(grouped
            .into_iter()
            .map(
                |(book_name, (entry_count, min_ir_version, max_ir_version))| {
                    BookIrFreshnessSummary {
                        book_name,
                        entry_count,
                        min_ir_version,
                        max_ir_version,
                    }
                },
            )
            .collect())
    }
    async fn count_compiled_units_for_books(
        &self,
        book_names: &[String],
    ) -> Result<usize, DomainError> {
        self.count_compiled_units_for_books_calls
            .fetch_add(1, Ordering::SeqCst);
        let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        let units = self.inner.units.lock().await;
        Ok(units
            .values()
            .filter(|u| allowed.contains(u.book_name.as_str()))
            .count())
    }
    async fn list_compiled_entries_for_keys(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
        self.list_compiled_entries_for_keys_calls
            .fetch_add(1, Ordering::SeqCst);
        let entries = self.inner.entries.lock().await;
        let mut seen = HashSet::<(&str, i64)>::new();
        let mut out = Vec::new();
        for (book, uid) in keys {
            if seen.insert((book.as_str(), *uid))
                && let Some(rec) = entries.get(&(book.clone(), *uid))
            {
                out.push(rec.clone());
            }
        }
        Ok(out)
    }
    async fn list_compiled_units_for_entries(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        self.list_compiled_units_for_entries_calls
            .fetch_add(1, Ordering::SeqCst);
        let key_set: HashSet<(&str, i64)> = keys.iter().map(|(b, u)| (b.as_str(), *u)).collect();
        let units = self.inner.units.lock().await;
        let mut out: Vec<CompiledUnit> = units
            .values()
            .filter(|u| key_set.contains(&(u.book_name.as_str(), u.uid)))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
        Ok(out)
    }
    async fn list_compiled_units_by_slots(
        &self,
        book_names: &[String],
        domain_slots: &[&str],
        limit_per_slot: usize,
    ) -> Result<Vec<CompiledUnit>, DomainError> {
        self.list_compiled_units_by_slots_calls
            .fetch_add(1, Ordering::SeqCst);
        let allowed_books: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        let allowed_slots: HashSet<&str> = domain_slots.iter().copied().collect();
        let units = self.inner.units.lock().await;
        let mut by_slot = BTreeMap::<String, Vec<CompiledUnit>>::new();
        for u in units.values() {
            if allowed_books.contains(u.book_name.as_str())
                && allowed_slots.contains(u.domain_slot.as_str())
            {
                let bucket = by_slot.entry(u.domain_slot.clone()).or_default();
                if bucket.len() < limit_per_slot {
                    bucket.push(u.clone());
                }
            }
        }
        Ok(by_slot.into_values().flatten().collect())
    }
    async fn list_compiled_triples_for_entries(
        &self,
        keys: &[(String, i64)],
        limit: usize,
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        self.list_compiled_triples_for_entries_calls
            .fetch_add(1, Ordering::SeqCst);
        let key_set: HashSet<(&str, i64)> = keys.iter().map(|(b, u)| (b.as_str(), *u)).collect();
        let triples = self.inner.triples.lock().await;
        Ok(triples
            .iter()
            .filter(|t| key_set.contains(&(t.book_name.as_str(), t.uid)))
            .take(limit)
            .cloned()
            .collect())
    }
    async fn list_compiled_triples_for_entities(
        &self,
        book_names: &[String],
        entities: &[String],
        limit: usize,
    ) -> Result<Vec<CompiledTriple>, DomainError> {
        self.list_compiled_triples_for_entities_calls
            .fetch_add(1, Ordering::SeqCst);
        let allowed_books: HashSet<&str> = book_names.iter().map(String::as_str).collect();
        let entity_set: HashSet<String> = entities
            .iter()
            .map(|e| e.trim().to_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        let triples = self.inner.triples.lock().await;
        Ok(triples
            .iter()
            .filter(|t| {
                allowed_books.contains(t.book_name.as_str())
                    && (entity_set.contains(&t.subject.to_lowercase())
                        || entity_set.contains(&t.object.to_lowercase()))
            })
            .take(limit)
            .cloned()
            .collect())
    }
}

#[tokio::test]
async fn v5_warm_turn_uses_indexed_on_demand_storage_with_zero_full_table_scans() {
    // 1. Small warm corpus (<= 250 units): ZERO full-table calls.
    let small_wi = Arc::new(CountingIndexedWorldInfoRepo::default());
    let small_ir = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let small_entry = make_entry(
        "热启动小书",
        1,
        "凯尔希",
        &["凯尔希"],
        "凯尔希是罗德岛医疗部负责人，常伴随神秘召唤物 Mon3tr「WARM_SMALL_OK」。",
        false,
    );
    small_wi
        .inner
        .put_book("热启动小书", 1, vec![small_entry])
        .await;
    let small_service = WorldCompilerService::new(small_wi.clone(), small_ir.clone());
    small_service
        .compile_books(
            &["热启动小书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("small book compile succeeds");

    small_wi.reset_counts();
    small_ir.reset_counts();

    let small_res = small_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "热启动小书".to_string())],
                user_input: "凯尔希今天在医疗室忙什么？".to_string(),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("small warm plan succeeds");

    assert!(small_res.brief.text.contains("WARM_SMALL_OK"));
    assert_eq!(small_wi.list_entries_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        small_wi.list_entries_for_books_calls.load(Ordering::SeqCst),
        0
    );
    assert_eq!(
        small_ir.list_compiled_entries_calls.load(Ordering::SeqCst),
        0
    );
    assert_eq!(small_ir.list_compiled_units_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        small_ir.list_compiled_triples_calls.load(Ordering::SeqCst),
        0
    );
    assert!(
        small_wi
            .list_entry_headers_for_books_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(small_ir.check_books_ir_summary_calls.load(Ordering::SeqCst) >= 1);
    assert!(
        small_ir
            .count_compiled_units_for_books_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(
        small_ir
            .list_compiled_entries_for_keys_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(
        small_ir
            .list_compiled_units_for_entries_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(
        small_ir
            .list_compiled_triples_for_entries_calls
            .load(Ordering::SeqCst)
            >= 1
    );

    // 2. Large warm corpus (> 250 units): exercises slot-indexed baseline + indexed candidate
    //    hydration + 1-hop indexed triple expansion + `get_entries_by_keys` verbatim closure
    //    with STRICTLY ZERO full-table scans!
    let large_wi = Arc::new(CountingIndexedWorldInfoRepo::default());
    let large_ir = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let mut entries = Vec::<WorldEntry>::with_capacity(305);
    for idx in 1..=300_i64 {
        entries.push(make_entry(
            "热启动大书",
            idx,
            &format!("冷门归档词条#{idx}"),
            &[&format!("冷门归档#{idx}")],
            &format!("这是第 {idx} 号荒原气象站的历史观测日志，记录常规风速与降水量。"),
            false,
        ));
    }
    let long_dress = format!(
        "<基础档案>\n{}\n</基础档案>\n\n<礼服与配饰>\n{}\n内侧编号：INDEXED-VERBATIM-9901。\n</礼服与配饰>",
        "圣路易斯是白鹰轻巡洋舰，举止从容优雅，偏爱精致晚礼服。".repeat(12),
        "礼服采用星辉银丝绸缎剪裁，肩带点缀蓝宝石胸针，裙摆饰有手工蕾丝暗纹。".repeat(12),
    );
    entries.push(make_entry(
        "热启动大书",
        500,
        "圣路易斯",
        &["圣路易斯"],
        &long_dress,
        false,
    ));
    entries.push(make_entry(
        "热启动大书",
        501,
        "玩法机制：星海检定",
        &["星海检定"],
        "【玩法机制】每次开启星海检定需投掷2d6并对照星轨表结算。",
        false,
    ));
    large_wi.inner.put_book("热启动大书", 1, entries).await;

    let large_service = WorldCompilerService::new(large_wi.clone(), large_ir.clone());
    large_service
        .compile_books(
            &["热启动大书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("large book compile succeeds");

    large_wi.reset_counts();
    large_ir.reset_counts();

    let large_res = large_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "热启动大书".to_string())],
                user_input: "圣路易斯那件晚礼服内侧的编号具体是多少？".to_string(),
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("large warm plan succeeds");

    assert!(
        large_res.brief.text.contains("INDEXED-VERBATIM-9901"),
        "large warm indexed retrieval + verbatim fetch must recall exact detail: {}",
        large_res.brief.text
    );
    assert!(
        large_res
            .admitted_entry_keys
            .contains(&("热启动大书".to_string(), 500)),
        "admitted_entry_keys must include 圣路易斯: {:?}",
        large_res.admitted_entry_keys
    );

    // STRICTLY ZERO full-table scans on warm turn!
    assert_eq!(
        large_wi.list_entries_calls.load(Ordering::SeqCst),
        0,
        "warm turn must never call list_entries"
    );
    assert_eq!(
        large_wi.list_entries_for_books_calls.load(Ordering::SeqCst),
        0,
        "warm turn must never call list_entries_for_books"
    );
    assert_eq!(
        large_ir.list_compiled_entries_calls.load(Ordering::SeqCst),
        0,
        "warm turn must never call list_compiled_entries"
    );
    assert_eq!(
        large_ir.list_compiled_units_calls.load(Ordering::SeqCst),
        0,
        "warm turn must never call list_compiled_units"
    );
    assert_eq!(
        large_ir.list_compiled_triples_calls.load(Ordering::SeqCst),
        0,
        "warm turn must never call list_compiled_triples"
    );

    // Confirm every indexed v13 query path was exercised on the large warm turn!
    assert!(
        large_wi
            .list_entry_headers_for_books_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(large_wi.get_entries_by_keys_calls.load(Ordering::SeqCst) >= 1);
    assert!(large_ir.check_books_ir_summary_calls.load(Ordering::SeqCst) >= 1);
    assert!(
        large_ir
            .count_compiled_units_for_books_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(
        large_ir
            .list_compiled_entries_for_keys_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(
        large_ir
            .list_compiled_units_for_entries_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(
        large_ir
            .list_compiled_units_by_slots_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(
        large_ir
            .list_compiled_triples_for_entries_calls
            .load(Ordering::SeqCst)
            >= 1
    );
    assert!(
        large_ir
            .list_compiled_triples_for_entities_calls
            .load(Ordering::SeqCst)
            >= 1
    );
}

// ============================================================================
// Codex Round 1 Planner Hardening Regression Tests (P1-02..P1-06, P2-07, P2-08)
// ============================================================================

type MockTokenCounterFn = Box<dyn Fn(&str) -> BriefTokenCount + Send + Sync>;
type MockFinalizeFn = Box<dyn Fn(&str, bool) -> String + Send + Sync>;

struct TransactionalMockEvaluator {
    supports_dynamic_ejs: bool,
    side_effects: std::sync::Mutex<Vec<String>>,
    finalize_invocations: std::sync::Mutex<Vec<(String, bool)>>,
    begin_calls: AtomicUsize,
    rollback_calls: AtomicUsize,
    evaluate_calls: AtomicUsize,
    finalize_calls: AtomicUsize,
    token_count_calls: AtomicUsize,
    eval_outputs: HashMap<(String, i64), (String, String)>,
    finalize_fn: MockFinalizeFn,
    token_count_fn: Option<MockTokenCounterFn>,
}

impl TransactionalMockEvaluator {
    fn new(
        eval_outputs: HashMap<(String, i64), (String, String)>,
        finalize_fn: impl Fn(&str, bool) -> String + Send + Sync + 'static,
        token_count_fn: Option<MockTokenCounterFn>,
    ) -> Self {
        Self {
            supports_dynamic_ejs: true,
            side_effects: std::sync::Mutex::new(Vec::new()),
            finalize_invocations: std::sync::Mutex::new(Vec::new()),
            begin_calls: AtomicUsize::new(0),
            rollback_calls: AtomicUsize::new(0),
            evaluate_calls: AtomicUsize::new(0),
            finalize_calls: AtomicUsize::new(0),
            token_count_calls: AtomicUsize::new(0),
            eval_outputs,
            finalize_fn: Box::new(finalize_fn),
            token_count_fn,
        }
    }

    fn with_supports_dynamic_ejs(mut self, enabled: bool) -> Self {
        self.supports_dynamic_ejs = enabled;
        self
    }

    fn recorded_side_effects(&self) -> Vec<String> {
        self.side_effects.lock().unwrap().clone()
    }

    fn recorded_finalize_invocations(&self) -> Vec<(String, bool)> {
        self.finalize_invocations.lock().unwrap().clone()
    }
}

#[async_trait]
impl WorldEntryRuntimeEvaluator for TransactionalMockEvaluator {
    fn supports_dynamic_ejs(&self) -> bool {
        self.supports_dynamic_ejs
    }

    fn begin_transaction(&self) -> usize {
        self.begin_calls.fetch_add(1, Ordering::SeqCst);
        self.side_effects.lock().unwrap().len()
    }

    fn rollback_transaction(&self, checkpoint_id: usize) {
        self.rollback_calls.fetch_add(1, Ordering::SeqCst);
        self.side_effects.lock().unwrap().truncate(checkpoint_id);
    }

    async fn evaluate_entry(&self, entry: &WorldEntry) -> Result<String, ApplicationError> {
        self.evaluate_calls.fetch_add(1, Ordering::SeqCst);
        let key = (entry.book_name.clone(), entry.uid);
        if let Some((tag, output)) = self.eval_outputs.get(&key) {
            self.side_effects.lock().unwrap().push(tag.clone());
            Ok(output.clone())
        } else {
            Ok(String::new())
        }
    }

    async fn finalize_unit_text(
        &self,
        text: &str,
        already_macro_expanded: bool,
    ) -> Result<String, ApplicationError> {
        self.finalize_calls.fetch_add(1, Ordering::SeqCst);
        self.finalize_invocations
            .lock()
            .unwrap()
            .push((text.to_string(), already_macro_expanded));
        Ok((self.finalize_fn)(text, already_macro_expanded))
    }

    async fn count_final_brief_tokens(&self, rendered_brief: &str) -> Option<BriefTokenCount> {
        self.token_count_calls.fetch_add(1, Ordering::SeqCst);
        self.token_count_fn.as_ref().map(|f| f(rendered_brief))
    }
}

#[tokio::test]
async fn p1_02_zero_explicit_budget_short_circuits_storage_llm_and_dynamic_ejs_side_effects() {
    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let ir_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());

    let ejs_entry = make_entry(
        "零预算神殿",
        1,
        "动态神殿机关",
        &["银门"],
        "<% setvar('visited', 1); if (getvar('door')) { %>银门开启<% } else { %>银门紧闭<% } %>",
        true,
    );
    wi_repo
        .inner
        .put_book("零预算神殿", 1, vec![ejs_entry])
        .await;

    let service = WorldCompilerService::new(wi_repo.clone(), ir_repo.clone());
    service
        .compile_books(
            &["零预算神殿".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile succeeds");
    wi_repo.reset_counts();
    ir_repo.reset_counts();

    let llm = MockCompilerLlm::new(|_| {
        panic!("LLM reconstructor must NEVER be invoked when explicit_token_budget == Some(0)")
    });
    let evaluator = TransactionalMockEvaluator::new(
        HashMap::from([(
            ("零预算神殿".to_string(), 1),
            ("visited=1".to_string(), "银门开启".to_string()),
        )]),
        |t, _| t.to_string(),
        None,
    );

    let res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "零预算神殿".to_string())],
                user_input: "我们走近银门检查机关。".to_string(),
                explicit_token_budget: Some(0),
                available_context_tokens: Some(32_000),
                use_llm_reconstructor: true,
                ..Default::default()
            },
            Some(&llm),
            Some(&evaluator),
        )
        .await
        .expect("zero explicit budget short-circuit succeeds");

    assert_eq!(res.trace.effective_token_ceiling, 0);
    assert_eq!(res.brief.estimated_tokens, 0);
    assert!(res.brief.text.is_empty());
    assert!(res.admitted_entry_keys.is_empty());
    assert_eq!(llm.call_count(), 0);
    assert_eq!(evaluator.begin_calls.load(Ordering::SeqCst), 0);
    assert_eq!(evaluator.evaluate_calls.load(Ordering::SeqCst), 0);
    assert_eq!(evaluator.finalize_calls.load(Ordering::SeqCst), 0);
    assert!(evaluator.recorded_side_effects().is_empty());
    assert_eq!(
        wi_repo
            .list_entry_headers_for_books_calls
            .load(Ordering::SeqCst),
        0
    );
    assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        ir_repo.check_books_ir_summary_calls.load(Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn p1_02_budget_evicted_dynamic_ejs_rolls_back_side_effects_while_retaining_admitted_dynamic()
{
    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let ir_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());

    let high_static = make_entry(
        "事务回滚书",
        1,
        "凯尔希角色核心档案",
        &["凯尔希"],
        &format!(
            "凯尔希是罗德岛医疗部负责人，冷静克制且掌握古老历史「STATIC_PRIMARY_KEPT」。{}",
            "她常驻舰桥与医疗区协调战略与矿石病研究，对关键誓言铭记于心。".repeat(4)
        ),
        false,
    );
    let kept_dynamic = make_entry(
        "事务回滚书",
        2,
        "凯尔希状态追踪",
        &["凯尔希"],
        "<% setvar('kal_seen', 1); if (getvar('alert')) { %>高警戒<% } else { %>常态<% } %>",
        false,
    );
    let evicted_dynamic = make_entry(
        "事务回滚书",
        3,
        "玩法机制：冗长战备结算协议",
        &["战备结算"],
        "<% setvar('evicted_side_effect', 1); if (getvar('war')) { %>全面动员<% } else { %>常规战备<% } %>",
        true,
    );

    wi_repo
        .inner
        .put_book(
            "事务回滚书",
            1,
            vec![high_static, kept_dynamic, evicted_dynamic],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo.clone(), ir_repo.clone());
    service
        .compile_books(
            &["事务回滚书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile succeeds");
    wi_repo.reset_counts();
    ir_repo.reset_counts();

    let evicted_long_output = format!(
        "【冗长战备协议EVICTED_DYNAMIC】{}",
        "这是一段极其冗长的后勤战备与多阶段资源调度条款，旨在超出紧缩预算从而被预算门禁淘汰。"
            .repeat(12)
    );
    let evaluator = TransactionalMockEvaluator::new(
        HashMap::from([
            (
                ("事务回滚书".to_string(), 2),
                (
                    "kept_dyn_2".to_string(),
                    "凯尔希当前处于常态值守状态「KEPT_DYNAMIC_OK」。".to_string(),
                ),
            ),
            (
                ("事务回滚书".to_string(), 3),
                ("evicted_dyn_3".to_string(), evicted_long_output),
            ),
        ]),
        |t, _| t.to_string(),
        None,
    );

    // Budget comfortably fits uid=1 + uid=2, while forcing uid=3 (evicted_dynamic) to be dropped.
    let res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "事务回滚书".to_string())],
                user_input: "凯尔希现在在舰桥上状态如何？".to_string(),
                explicit_token_budget: Some(260),
                ..Default::default()
            },
            None,
            Some(&evaluator),
        )
        .await
        .expect("transactional budget eviction plan succeeds");

    assert!(
        res.brief.text.contains("STATIC_PRIMARY_KEPT"),
        "high-priority static entry must be retained: {}",
        res.brief.text
    );
    assert!(
        res.brief.text.contains("KEPT_DYNAMIC_OK"),
        "admitted dynamic entry must be retained: {}",
        res.brief.text
    );
    assert!(
        !res.brief.text.contains("EVICTED_DYNAMIC"),
        "budget-evicted dynamic entry must not appear in brief: {}",
        res.brief.text
    );
    assert!(
        res.admitted_entry_keys
            .contains(&("事务回滚书".to_string(), 1))
            && res
                .admitted_entry_keys
                .contains(&("事务回滚书".to_string(), 2))
            && !res
                .admitted_entry_keys
                .contains(&("事务回滚书".to_string(), 3)),
        "admitted_entry_keys must exactly match final brief contents: {:?}",
        res.admitted_entry_keys
    );
    assert!(
        evaluator.rollback_calls.load(Ordering::SeqCst) >= 1,
        "rollback_transaction must fire when an evaluated dynamic entry is dropped by budget"
    );
    assert_eq!(
        evaluator.recorded_side_effects(),
        vec!["kept_dyn_2".to_string()],
        "ONLY admitted dynamic entry side effects may remain; evicted dynamic entry must be 100% rolled back"
    );
    assert_eq!(
        wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst),
        1,
        "deterministic replay loop must perform zero extra get_entries_by_keys SQLite IO"
    );
}

#[tokio::test]
async fn p1_03_multi_heading_long_conditional_ejs_blocks_all_chunks_without_runtime_and_emits_once_with_runtime()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let ir_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let long_ejs_content = format!(
        "<% if (getvar('quest_phase') === 1) {{ %>\n\
         ## 第一章\n{}\nBRANCH_A_CH1_SECRET。\n\n\
         ## 第二章\n{}\nBRANCH_A_CH2_PURE_PROSE_NO_TAG。\n\n\
         ## 第三章\n{}\nBRANCH_A_CH3_SECRET。\n\
         <% }} else {{ %>\n\
         ## 第四章\n{}\nBRANCH_B_ALT_SECRET。\n\
         <% }} %>",
        "北境冰原的古老观测塔在暴风雪中沉默伫立，青铜浑天仪正随着星象缓慢运转。".repeat(7),
        "塔身中层的石室存放着历代观星者手绘的星轨图谱与暗金铭文手札，毫无模板标记。".repeat(7),
        "顶层祭坛的霜晶棱镜唯有在极夜降临时才会折射出通往地下秘库的湛蓝光束。".repeat(7),
        "观测塔早已崩塌成冰霜废墟，通往秘库的旧阶梯被万载玄冰彻底封死。".repeat(7),
    );
    let long_entry = make_entry(
        "长卷动态书",
        1,
        "北境观测塔",
        &["观测塔", "北境观测塔"],
        &long_ejs_content,
        false,
    );
    wi_repo
        .put_book("长卷动态书", 1, vec![long_entry.clone()])
        .await;

    let service = WorldCompilerService::new(wi_repo.clone(), ir_repo.clone());
    service
        .compile_books(
            &["长卷动态书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile succeeds");

    let compiled_units = ir_repo
        .list_compiled_units(&["长卷动态书".to_string()])
        .await
        .unwrap();
    assert!(
        compiled_units.len() >= 3,
        "expected >= 3 split chunks across multi-heading conditional EJS, got {}",
        compiled_units.len()
    );
    assert!(
        compiled_units.iter().all(|u| u.requires_runtime_eval),
        "local_compiler must already mark every chunk requires_runtime_eval=true"
    );

    // Simulate a legacy/partially-flagged cache where a middle chunk lost `requires_runtime_eval`
    // and contains plain prose: Planner MUST still enforce whole-entry dynamic EJS protection!
    {
        let mut units_guard = ir_repo.units.lock().await;
        let middle_id = compiled_units[1].unit_id.clone();
        if let Some(middle_unit) = units_guard.get_mut(&middle_id) {
            middle_unit.requires_runtime_eval = false;
            middle_unit.compact_text =
                "LEGACY_UNFLAGGED_CH2_LEAK：塔身中层石室存有星轨图谱。".to_string();
        }
    }

    let req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, "长卷动态书".to_string())],
        user_input: "请描述北境观测塔的具体结构、编号与各章节细节。".to_string(),
        enable_atomic_closure: true,
        ..Default::default()
    };

    // 1. Without runtime evaluator: ALL chunks blocked, ZERO leaks (including the legacy unflagged chunk).
    let no_rt = service
        .plan_world_context(&req, None)
        .await
        .expect("plan without runtime evaluator succeeds");
    assert!(
        no_rt.brief.text.is_empty(),
        "without runtime evaluator, every chunk of a dynamic EJS entry must be blocked: {}",
        no_rt.brief.text
    );
    assert!(
        !no_rt.brief.text.contains("LEGACY_UNFLAGGED_CH2_LEAK")
            && !no_rt.brief.text.contains("BRANCH_A")
            && !no_rt.brief.text.contains("BRANCH_B")
            && !no_rt.brief.text.contains("<%"),
        "zero sibling or raw EJS content may leak: {}",
        no_rt.brief.text
    );
    assert!(no_rt.admitted_entry_keys.is_empty());
    assert!(
        no_rt.trace.blocked_guarded_predicates.iter().any(|b| {
            b.contains("长卷动态书#1") && b.contains("unevaluated_dynamic_ejs_requires_runtime")
        }),
        "expected unevaluated_dynamic_ejs_requires_runtime trace entry: {:?}",
        no_rt.trace.blocked_guarded_predicates
    );

    // 2. With runtime evaluator: evaluated & emitted ONCE, ZERO duplicate sibling chunks.
    let evaluator = TransactionalMockEvaluator::new(
        HashMap::from([(
            ("长卷动态书".to_string(), 1),
            (
                "tower_eval".to_string(),
                "运行时分支结果：观测塔正处于第一阶段星象运转中「EVAL_SINGLE_SHOT」。".to_string(),
            ),
        )]),
        |t, _| t.to_string(),
        None,
    );
    let with_rt = service
        .plan_world_context_with_evaluator(&req, None, Some(&evaluator))
        .await
        .expect("plan with runtime evaluator succeeds");

    assert_eq!(
        evaluator.evaluate_calls.load(Ordering::SeqCst),
        1,
        "whole dynamic EJS entry must be evaluated strictly once"
    );
    assert_eq!(
        with_rt.brief.text.matches("EVAL_SINGLE_SHOT").count(),
        1,
        "evaluated dynamic output must appear exactly once: {}",
        with_rt.brief.text
    );
    assert!(
        !with_rt.brief.text.contains("LEGACY_UNFLAGGED_CH2_LEAK")
            && !with_rt.brief.text.contains("BRANCH_A")
            && !with_rt.brief.text.contains("BRANCH_B"),
        "no sibling static/legacy chunk may co-emit alongside runtime EJS output: {}",
        with_rt.brief.text
    );
    assert_eq!(
        with_rt.admitted_entry_keys,
        vec![("长卷动态书".to_string(), 1)]
    );
}

#[tokio::test]
async fn p1_04_macro_regex_expansion_and_real_tokenizer_overflow_evicts_low_priority_rolls_back_and_preserves_valid_xml()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let ir_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let high_static = make_entry(
        "真实分词门禁书",
        1,
        "阿米娅核心档案",
        &["阿米娅"],
        "阿米娅正在罗德岛舰桥审阅行动简报「HIGH_STATIC_RETAINED」。",
        false,
    );
    let low_dynamic = make_entry(
        "真实分词门禁书",
        2,
        "辅助背景备注",
        &["后勤备注"],
        "<% setvar('macro_boom', 1); if (getvar('flag')) { %>MACRO_EXPAND<% } else { %>IDLE<% } %>",
        true,
    );
    wi_repo
        .put_book("真实分词门禁书", 1, vec![high_static, low_dynamic])
        .await;

    let service = WorldCompilerService::new(wi_repo, ir_repo);
    let evaluator = TransactionalMockEvaluator::new(
        HashMap::from([(
            ("真实分词门禁书".to_string(), 2),
            (
                "macro_boom=1".to_string(),
                "短动态文本 MACRO_EXPAND".to_string(),
            ),
        )]),
        |text, _| {
            // Simulate macro/WorldInfo regex expansion blowing up the low-priority unit body.
            text.replace(
                "MACRO_EXPAND",
                &"INFLATED_MACRO_BODY_膨胀正文扩展段。".repeat(25),
            )
        },
        Some(Box::new(|rendered_brief: &str| {
            if rendered_brief.contains("INFLATED_MACRO_BODY") {
                // Real tokenizer reports heavy overflow (> 120 budget).
                BriefTokenCount::Exact(280)
            } else if rendered_brief.trim().is_empty() {
                BriefTokenCount::Exact(0)
            } else {
                // Real tokenizer count once the inflated low-priority unit is evicted.
                BriefTokenCount::Exact(76)
            }
        })),
    );

    let res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "真实分词门禁书".to_string())],
                user_input: "阿米娅现在在舰桥做什么？".to_string(),
                explicit_token_budget: Some(120),
                ..Default::default()
            },
            None,
            Some(&evaluator),
        )
        .await
        .expect("real tokenizer overflow convergence succeeds");

    assert!(
        evaluator.rollback_calls.load(Ordering::SeqCst) >= 1,
        "real tokenizer overflow must trigger rollback & deterministic replay"
    );
    assert!(
        evaluator.recorded_side_effects().is_empty(),
        "evicted low-priority dynamic entry must have zero remaining side effects: {:?}",
        evaluator.recorded_side_effects()
    );
    assert_eq!(res.brief.estimated_tokens, 76);
    assert_eq!(res.trace.brief_tokens, 76);
    assert!(res.brief.estimated_tokens <= 120);
    assert!(
        res.brief.text.starts_with("<scene_brief>\n")
            && res.brief.text.ends_with("\n</scene_brief>"),
        "final <scene_brief> XML must remain structurally intact with zero raw truncation: {}",
        res.brief.text
    );
    assert!(
        res.brief.text.contains("HIGH_STATIC_RETAINED")
            && !res.brief.text.contains("INFLATED_MACRO_BODY"),
        "high-priority static unit must remain while inflated low-priority unit is evicted: {}",
        res.brief.text
    );
    assert_eq!(
        res.admitted_entry_keys,
        vec![("真实分词门禁书".to_string(), 1)],
        "admitted_entry_keys must strictly match final retained brief items"
    );
}

#[tokio::test]
async fn p2_07_selective_and_regex_respect_native_scan_window_depth_extended_messages_and_topic_pivot()
 {
    use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let ir_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Entry 1: AND_ANY secondary key in older history (msg #0 of 6); entry overrides scan_depth=6.
    let mut override_depth_and_any = make_entry(
        "原生窗口书",
        1,
        "深层开锁秘技",
        &["开锁术"],
        "覆写扫描深度为6的开锁术「P207_OVERRIDE_AND_ANY_OK」。",
        false,
    );
    override_depth_and_any.selective = true;
    override_depth_and_any.selective_logic = SelectiveLogic::AndAny;
    override_depth_and_any.secondary_keys = vec!["古老盗贼密语".to_string()];
    override_depth_and_any.scan_depth = Some(6);
    refresh_entry_derived_fields(&mut override_depth_and_any, false);

    // Entry 2: AND_ANY secondary key in older history (msg #0 of 6); inherits global scan_depth=2 -> BLOCKED.
    let mut global_depth_and_any = make_entry(
        "原生窗口书",
        2,
        "浅层开锁秘技",
        &["开锁术"],
        "仅跟随全局深度2的开锁术「P207_GLOBAL_AND_ANY_SHOULD_BLOCK」。",
        false,
    );
    global_depth_and_any.selective = true;
    global_depth_and_any.selective_logic = SelectiveLogic::AndAny;
    global_depth_and_any.secondary_keys = vec!["古老盗贼密语".to_string()];
    global_depth_and_any.scan_depth = None;
    refresh_entry_derived_fields(&mut global_depth_and_any, false);

    // Entry 3: NOT_ANY secondary key present in extension scan message (within depth=2) even under
    // TopicPivot -> MUST BE BLOCKED (must not leak due to TopicPivot truncating selective haystack).
    let mut ext_not_any = make_entry(
        "原生窗口书",
        3,
        "潜行开锁术",
        &["开锁术"],
        "警卫不在场时才能发动的潜行开锁术「P207_NOT_ANY_SHOULD_BLOCK」。",
        false,
    );
    ext_not_any.selective = true;
    ext_not_any.selective_logic = SelectiveLogic::NotAny;
    ext_not_any.secondary_keys = vec!["警卫巡逻".to_string()];
    ext_not_any.scan_depth = None;
    refresh_entry_derived_fields(&mut ext_not_any, false);

    // Entry 4: /regex/ key matches msg #0 ("第一道门") via entry scan_depth=6 even under TopicPivot -> ADMITTED.
    let mut deep_regex = make_entry(
        "原生窗口书",
        4,
        "深层机关门",
        &["/第[一二三]道门/"],
        "深层原生扫描窗口触发的青铜机关门「P207_DEEP_REGEX_OK」。",
        false,
    );
    deep_regex.scan_depth = Some(6);
    refresh_entry_derived_fields(&mut deep_regex, false);

    // Entry 5: /regex/ key with scan_depth=1 only scans latest message (no "第X道门") -> BLOCKED.
    let mut shallow_regex = make_entry(
        "原生窗口书",
        5,
        "浅层机关门",
        &["/第[一二三]道门/"],
        "浅层深度1不应被更早消息触发的机关门「P207_SHALLOW_REGEX_SHOULD_BLOCK」。",
        false,
    );
    shallow_regex.scan_depth = Some(1);
    refresh_entry_derived_fields(&mut shallow_regex, false);

    wi_repo
        .put_book(
            "原生窗口书",
            1,
            vec![
                override_depth_and_any,
                global_depth_and_any,
                ext_not_any,
                deep_regex,
                shallow_regex,
            ],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, ir_repo);

    // 6 scan messages:
    //   [0] older history containing secondary key "古老盗贼密语" + regex target "第一道门"
    //   [1..3] filler turns pushing [0] beyond global scan_depth=2
    //   [4] scan-enabled extension prompt / named message containing "警卫巡逻" (within depth=2)
    //   [5] current user input with explicit TopicPivot cue ("换个话题") + "开锁术"
    let user_input = "换个话题，我们去会议室讨论开锁术。".to_string();
    let scan_messages = vec![
        "艾琳: 她低声念出古老盗贼密语，并指向第一道门。".to_string(),
        "我们在旅馆歇息了一晚。".to_string(),
        "清晨穿过集市补给干粮。".to_string(),
        "午后听说了城堡的传闻。".to_string(),
        "[ExtensionScan] 当前区域有重装警卫巡逻。".to_string(),
        user_input.clone(),
    ];

    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "原生窗口书".to_string())],
                chat_history: vec![
                    (
                        "user".to_string(),
                        "艾琳: 她低声念出古老盗贼密语，并指向第一道门。".to_string(),
                    ),
                    (
                        "assistant".to_string(),
                        "我们在旅馆歇息了一晚。".to_string(),
                    ),
                ],
                user_input,
                green_light_config: Some(GreenLightConfig {
                    scan_depth: 2,
                    case_sensitive: false,
                    match_whole_words: false,
                    ..Default::default()
                }),
                scan_context: Some(GreenLightScanContext {
                    total_chat_messages: 6,
                    messages: scan_messages,
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("native scan window plan succeeds");

    assert!(
        res.brief.text.contains("P207_OVERRIDE_AND_ANY_OK"),
        "entry overriding scan_depth=6 must see older secondary key even under TopicPivot: {}",
        res.brief.text
    );
    assert!(
        !res.brief.text.contains("P207_GLOBAL_AND_ANY_SHOULD_BLOCK"),
        "entry inheriting global scan_depth=2 must NOT see msg #0 secondary key: {}",
        res.brief.text
    );
    assert!(
        !res.brief.text.contains("P207_NOT_ANY_SHOULD_BLOCK"),
        "NOT_ANY entry must respect extension scan message within scan_depth=2 even under TopicPivot: {}",
        res.brief.text
    );
    assert!(
        res.brief.text.contains("P207_DEEP_REGEX_OK"),
        "regex key with entry scan_depth=6 must match msg #0 in native scan window even under TopicPivot: {}",
        res.brief.text
    );
    assert!(
        !res.brief.text.contains("P207_SHALLOW_REGEX_SHOULD_BLOCK"),
        "regex key with entry scan_depth=1 must NOT match older history outside window: {}",
        res.brief.text
    );
}

#[tokio::test]
async fn p2_08_single_pass_non_idempotent_finalize_unit_text_never_double_applies_or_corrupts_xml_tags()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let ir_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let static_entry = make_entry(
        "单次后处理书",
        1,
        "静态词条",
        &["星港"],
        "星港港口说明包含静态标记 foo 文本。",
        false,
    );
    let dynamic_entry = make_entry(
        "单次后处理书",
        2,
        "动态词条",
        &["星港"],
        "<% if (getvar('open')) { %>动态开放 foo 文本<% } else { %>动态关闭<% } %>",
        false,
    );
    wi_repo
        .put_book("单次后处理书", 1, vec![static_entry, dynamic_entry])
        .await;

    let service = WorldCompilerService::new(wi_repo, ir_repo);
    let evaluator = TransactionalMockEvaluator::new(
        HashMap::from([(
            ("单次后处理书".to_string(), 2),
            (
                "dyn_open".to_string(),
                "星港动态航道包含动态标记 foo 文本。".to_string(),
            ),
        )]),
        |text, _| {
            // Non-idempotent rewrite (`foo -> foo!`) PLUS an adversarial XML-tag rewrite to prove
            // `finalize_unit_text` runs strictly on unit bodies BEFORE `<scene_brief>` wrapping.
            text.replace("foo", "foo!")
                .replace("<scene_brief>", "[CORRUPTED_OPEN]")
                .replace("</scene_brief>", "[CORRUPTED_CLOSE]")
        },
        None,
    );

    let res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "单次后处理书".to_string())],
                user_input: "我们抵达星港，查看港口与动态航道状况。".to_string(),
                ..Default::default()
            },
            None,
            Some(&evaluator),
        )
        .await
        .expect("single-pass finalize_unit_text plan succeeds");

    assert!(
        res.brief.text.contains("静态标记 foo! 文本"),
        "static entry body must receive finalize_unit_text exactly once: {}",
        res.brief.text
    );
    assert!(
        res.brief.text.contains("动态标记 foo! 文本"),
        "dynamic EJS entry body must receive finalize_unit_text exactly once: {}",
        res.brief.text
    );
    assert!(
        !res.brief.text.contains("foo!!"),
        "non-idempotent WorldInfo regex must NEVER be double-applied: {}",
        res.brief.text
    );
    assert!(
        res.brief.text.starts_with("<scene_brief>\n")
            && res.brief.text.ends_with("\n</scene_brief>")
            && !res.brief.text.contains("[CORRUPTED_OPEN]")
            && !res.brief.text.contains("[CORRUPTED_CLOSE]"),
        "<scene_brief> XML wrapper tags must NEVER be rewritten by unit regexes: {}",
        res.brief.text
    );
    assert_eq!(
        evaluator.finalize_calls.load(Ordering::SeqCst),
        2,
        "each of the 2 admitted units must pass through finalize_unit_text strictly once"
    );
}

#[tokio::test]
async fn p1_06_preloaded_headers_eliminates_duplicate_header_query_on_warm_path() {
    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let ir_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());

    let entry = make_entry(
        "预加载头书",
        1,
        "银灰",
        &["银灰"],
        "银灰是喀兰贸易公司董事长，手持真银斩长剑「P106_PRELOADED_OK」。",
        false,
    );
    let preloaded = Arc::new(vec![WorldEntryHeader::from_entry(&entry)]);
    wi_repo.inner.put_book("预加载头书", 1, vec![entry]).await;

    let service = WorldCompilerService::new(wi_repo.clone(), ir_repo.clone());
    service
        .compile_books(
            &["预加载头书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile succeeds");
    wi_repo.reset_counts();
    ir_repo.reset_counts();

    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "预加载头书".to_string())],
                user_input: "银灰今天在喀兰贸易公司有什么事务？".to_string(),
                preloaded_headers: Some(preloaded),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("preloaded_headers warm plan succeeds");

    assert!(res.brief.text.contains("P106_PRELOADED_OK"));
    assert_eq!(
        wi_repo
            .list_entry_headers_for_books_calls
            .load(Ordering::SeqCst),
        0,
        "warm path with preloaded_headers must make ZERO list_entry_headers_for_books calls"
    );
}

// ============================================================================
// Codex Round 2 Planner Hardening Regression Tests (R2-P1-02, R2-P2-01..03)
// ============================================================================

#[tokio::test]
async fn r2_p1_02_supports_dynamic_ejs_false_blocks_dynamic_while_keeping_static_finalize_and_tokenizer_gate()
 {
    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let ir_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());

    let static_entry = make_entry(
        "禁动态保门禁书",
        1,
        "星港静默档案",
        &["星港"],
        "星港主锚地向 {{user}} 开放泊位「STATIC_KEEP_RAW」。",
        false,
    );
    let dynamic_entry = make_entry(
        "禁动态保门禁书",
        2,
        "星港动态门禁",
        &["星港"],
        "<% setvar('vip_check', 1); if (getvar('vip')) { %>VIP秘密通道「DYN_BRANCH_A」<% } else { %>普通安检通道「DYN_BRANCH_B」<% } %>",
        false,
    );
    wi_repo
        .inner
        .put_book("禁动态保门禁书", 1, vec![static_entry, dynamic_entry])
        .await;

    let service = WorldCompilerService::new(wi_repo.clone(), ir_repo.clone());
    service
        .compile_books(
            &["禁动态保门禁书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile succeeds");
    wi_repo.reset_counts();
    ir_repo.reset_counts();

    let evaluator = TransactionalMockEvaluator::new(
        HashMap::from([(
            ("禁动态保门禁书".to_string(), 2),
            (
                "should_never_run".to_string(),
                "VIP秘密通道「DYN_BRANCH_A」".to_string(),
            ),
        )]),
        |text, already_macro_expanded| {
            let expanded = if already_macro_expanded {
                text.to_string()
            } else {
                text.replace("{{user}}", "博士")
            };
            expanded.replace("STATIC_KEEP_RAW", "STATIC_FINALIZED_OK")
        },
        Some(Box::new(|_| BriefTokenCount::Exact(64))),
    )
    .with_supports_dynamic_ejs(false);

    let res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "禁动态保门禁书".to_string())],
                user_input: "我们抵达星港停泊并查看通道状况。".to_string(),
                explicit_token_budget: Some(200),
                ..Default::default()
            },
            None,
            Some(&evaluator),
        )
        .await
        .expect("supports_dynamic_ejs=false plan succeeds");

    // Dynamic EJS entry must be strictly blocked with zero evaluation or raw-entry fetch.
    assert_eq!(
        evaluator.evaluate_calls.load(Ordering::SeqCst),
        0,
        "evaluate_entry must NEVER be called when supports_dynamic_ejs() == false"
    );
    assert!(evaluator.recorded_side_effects().is_empty());
    assert_eq!(
        wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst),
        0,
        "raw entry must NOT be fetched for dynamic EJS when supports_dynamic_ejs() == false"
    );
    assert!(
        !res.brief.text.contains("DYN_BRANCH_A")
            && !res.brief.text.contains("DYN_BRANCH_B")
            && !res.brief.text.contains("<%"),
        "blocked dynamic EJS entry must never appear in brief: {}",
        res.brief.text
    );
    assert!(
        res.trace.blocked_guarded_predicates.iter().any(|b| {
            b.contains("禁动态保门禁书#2") && b.contains("unevaluated_dynamic_ejs_requires_runtime")
        }),
        "blocked dynamic EJS entry must be logged in blocked_guarded_predicates: {:?}",
        res.trace.blocked_guarded_predicates
    );
    assert_eq!(
        res.admitted_entry_keys,
        vec![("禁动态保门禁书".to_string(), 1)],
        "blocked dynamic entry must not enter admitted_entry_keys"
    );

    // Static entry must still pass through finalize_unit_text(..., false) and tokenizer gate.
    assert!(
        res.brief
            .text
            .contains("向 博士 开放泊位「STATIC_FINALIZED_OK」"),
        "static unit must still run macro + WorldInfo regex finalization: {}",
        res.brief.text
    );
    assert_eq!(evaluator.finalize_calls.load(Ordering::SeqCst), 1);
    let finalize_calls = evaluator.recorded_finalize_invocations();
    assert_eq!(finalize_calls.len(), 1);
    assert!(
        !finalize_calls[0].1,
        "static unit must pass already_macro_expanded == false"
    );
    assert_eq!(evaluator.token_count_calls.load(Ordering::SeqCst), 1);
    assert_eq!(res.brief.estimated_tokens, 64);
    assert_eq!(res.trace.brief_tokens, 64);
}

#[tokio::test]
async fn r2_p2_01_finalize_unit_text_passes_already_macro_expanded_true_only_for_dynamic_ejs() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let ir_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let static_entry = make_entry(
        "防二次宏展开书",
        1,
        "星港静态说明",
        &["星港"],
        "静态说明：欢迎 {{user}}，标记 foo。",
        false,
    );
    let dynamic_entry = make_entry(
        "防二次宏展开书",
        2,
        "星港动态指令",
        &["星港"],
        "<% if (getvar('open')) { %>动态指令：欢迎 {{user}}<% } else { %>关闭<% } %>",
        false,
    );
    wi_repo
        .put_book("防二次宏展开书", 1, vec![static_entry, dynamic_entry])
        .await;

    let service = WorldCompilerService::new(wi_repo, ir_repo);
    let evaluator = TransactionalMockEvaluator::new(
        HashMap::from([(
            ("防二次宏展开书".to_string(), 2),
            (
                "dyn_macro_once".to_string(),
                // Simulates TemplateSession::evaluate_segment_in_book already expanding macros once,
                // where the evaluated result itself contains literal `{{literal_macro}}` text.
                "动态结果：玩家名字叫 {{literal_macro}}，标记 foo。".to_string(),
            ),
        )]),
        |text, already_macro_expanded| {
            let after_macro = if already_macro_expanded {
                text.to_string()
            } else {
                text.replace("{{user}}", "博士")
                    .replace("{{literal_macro}}", "[DOUBLE_EXPANDED_BUG]")
            };
            // Single WorldInfo regex pass still runs on BOTH static and dynamic units.
            after_macro.replace("foo", "foo_regex_once")
        },
        None,
    );

    let res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "防二次宏展开书".to_string())],
                user_input: "我们在星港查看港口说明与动态指令。".to_string(),
                ..Default::default()
            },
            None,
            Some(&evaluator),
        )
        .await
        .expect("single macro expansion plan succeeds");

    assert!(
        res.brief
            .text
            .contains("静态说明：欢迎 博士，标记 foo_regex_once"),
        "static unit must undergo 1x macro expansion + 1x WorldInfo regex: {}",
        res.brief.text
    );
    assert!(
        res.brief
            .text
            .contains("动态结果：玩家名字叫 {{literal_macro}}，标记 foo_regex_once"),
        "dynamic EJS unit must skip second macro expansion while still running 1x WorldInfo regex: {}",
        res.brief.text
    );
    assert!(
        !res.brief.text.contains("[DOUBLE_EXPANDED_BUG]"),
        "dynamic EJS unit must NEVER undergo a second macro expansion: {}",
        res.brief.text
    );

    let invocations = evaluator.recorded_finalize_invocations();
    assert_eq!(
        invocations.len(),
        2,
        "expected exactly 2 finalize_unit_text invocations: {invocations:?}"
    );
    let static_call = invocations
        .iter()
        .find(|(text, _)| text.contains("静态说明"))
        .expect("static unit must be finalized");
    let dynamic_call = invocations
        .iter()
        .find(|(text, _)| text.contains("动态结果"))
        .expect("dynamic unit must be finalized");
    assert!(
        !static_call.1,
        "static unit must receive already_macro_expanded == false"
    );
    assert!(
        dynamic_call.1,
        "dynamic EJS unit must receive already_macro_expanded == true"
    );
}

#[tokio::test]
async fn r2_p2_02_estimated_fallback_token_count_logs_diagnostic_and_enforces_conservative_margin()
{
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let ir_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let high_static = make_entry(
        "分词降级余量书",
        1,
        "阿米娅核心档案",
        &["阿米娅"],
        "阿米娅是罗德岛领导者，正在指挥舰桥「FALLBACK_HIGH_KEPT」。",
        false,
    );
    let low_static = make_entry(
        "分词降级余量书",
        2,
        "后勤补充备注",
        &["后勤补充"],
        "后勤补给清单与仓库巡检记录「FALLBACK_LOW_EVICTED」。",
        true,
    );
    wi_repo
        .put_book("分词降级余量书", 1, vec![high_static, low_static])
        .await;

    let service = WorldCompilerService::new(wi_repo, ir_repo);
    let evaluator = TransactionalMockEvaluator::new(
        HashMap::new(),
        |t, _| t.to_string(),
        Some(Box::new(|rendered_brief: &str| {
            if rendered_brief.contains("FALLBACK_LOW_EVICTED") {
                // Raw fallback estimate 92 <= budget(100), but with conservative +15% safety
                // margin: ceil(92 * 115 / 100) = 106 > 100 -> must trigger low-priority eviction!
                BriefTokenCount::EstimatedFallback(92)
            } else {
                // After evicting low-priority unit: ceil(60 * 115 / 100) = 69 <= 100.
                BriefTokenCount::EstimatedFallback(60)
            }
        })),
    );

    let res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "分词降级余量书".to_string())],
                user_input: "阿米娅现在在舰桥上做什么？".to_string(),
                explicit_token_budget: Some(100),
                ..Default::default()
            },
            None,
            Some(&evaluator),
        )
        .await
        .expect("estimated fallback conservative convergence succeeds");

    let fallback_diag = "planner tokenizer_unavailable_fallback: using conservative 15% safety margin on estimated token count";
    let diag_count = res
        .trace
        .diagnostics
        .iter()
        .filter(|d| d.as_str() == fallback_diag)
        .count();
    assert_eq!(
        diag_count, 1,
        "tokenizer_unavailable_fallback diagnostic must be logged exactly once across convergence iterations: {:?}",
        res.trace.diagnostics
    );
    assert_eq!(
        evaluator.token_count_calls.load(Ordering::SeqCst),
        2,
        "first iteration (92 -> conservative 106 > 100) must trigger replay and converge on second iteration"
    );
    assert!(
        res.brief.text.contains("FALLBACK_HIGH_KEPT")
            && !res.brief.text.contains("FALLBACK_LOW_EVICTED"),
        "conservative 15% margin must evict low-priority unit while retaining high-priority unit: {}",
        res.brief.text
    );
    assert_eq!(res.brief.estimated_tokens, 69);
    assert_eq!(res.trace.brief_tokens, 69);
    assert!(res.brief.estimated_tokens <= 100);
    assert!(res.trace.brief_tokens <= 100);
    assert_eq!(
        res.admitted_entry_keys,
        vec![("分词降级余量书".to_string(), 1)]
    );
}

#[tokio::test]
async fn r2_p2_03_stale_v5_dynamic_ir_recompiles_to_v6_and_eliminates_leaked_branch_summary() {
    const { assert!(WORLD_IR_VERSION >= 6) };

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let raw_content = format!(
        "寒霜秘库位于北境雪原深处。\n\
         <% if (getvar('vault_unlocked')) {{ %>\n\
         ## 秘库内室\n{}秘库内室藏有霜银圣杯「V5_GUARDED_BRANCH_A_SECRET」。\n\
         <% }} else {{ %>\n\
         ## 封锁警报\n{}秘库入口已触发永冻封锁「V5_GUARDED_BRANCH_B_SECRET」。\n\
         <% }} %>",
        "古老冰壁上铭刻着第一纪元的星辰符文与封印阵列。".repeat(4),
        "寒霜守卫会在任何擅闯者踏入石阶时瞬间苏醒并发动攻击。".repeat(4),
    );
    let entry = make_entry(
        "旧v5缓存书",
        960,
        "寒霜秘库",
        &["寒霜秘库", "秘库"],
        &raw_content,
        false,
    );

    let leaked_v5_summary = "LEAKED_V5_BRANCH_SUMMARY: 秘库内室藏有霜银圣杯「V5_GUARDED_BRANCH_A_SECRET」 / 秘库入口已触发永冻封锁「V5_GUARDED_BRANCH_B_SECRET」";

    // Pre-populate a stale v5 persisted IR record matching the unchanged live entry in every
    // other field (content_sha256, input_fingerprint, compiled_at_ms, manifest revision) so ONLY
    // `ir_version = 5 < WORLD_IR_VERSION` triggers automatic invalidation and recompilation.
    let stale_v5_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "旧v5缓存书".to_string(),
            uid: 960,
            content_sha256: entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&entry),
            ir_version: 5,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: leaked_v5_summary.to_string(),
            disambiguation_hints: vec!["霜银圣杯".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: true,
            compiled_at_ms: entry.updated_at_ms + 5_000,
        },
        units: vec![CompiledUnit {
            unit_id: "旧v5缓存书#960#u00:core".to_string(),
            book_name: "旧v5缓存书".to_string(),
            uid: 960,
            content_sha256: entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "寒霜秘库 · 秘库内室".to_string(),
            compact_text: leaked_v5_summary.to_string(),
            activation_condition: "提及寒霜秘库时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["寒霜秘库".to_string(), "霜银圣杯".to_string()],
            byte_start: 0,
            byte_end: raw_content.len(),
            token_count: entry.token_count,
            requires_runtime_eval: false,
        }],
        triples: Vec::new(),
    };
    let manifest = CompiledBookManifest {
        book_name: "旧v5缓存书".to_string(),
        book_revision: 1,
        book_role: "lore".to_string(),
        domain_summary: "旧版 v5 动态 EJS 泄漏缓存自动失效重编测试".to_string(),
        skill_slots: Vec::new(),
        entity_count: 1,
        compiled_entry_count: 1,
        updated_at_ms: entry.updated_at_ms + 5_000,
    };

    wi_repo.put_book("旧v5缓存书", 1, vec![entry]).await;
    compiler_repo
        .upsert_compiled_book_bundles(vec![stale_v5_bundle], Some(manifest))
        .await
        .unwrap();

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "旧v5缓存书".to_string())],
                user_input: "寒霜秘库里面有什么？".to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("planner auto-invalidates stale v5 IR and succeeds");

    let persisted_entries = compiler_repo
        .list_compiled_entries(&["旧v5缓存书".to_string()])
        .await
        .unwrap();
    assert_eq!(persisted_entries.len(), 1);
    let rec = &persisted_entries[0];
    assert_eq!(
        rec.ir_version, WORLD_IR_VERSION,
        "stale v5 persisted IR must automatically recompile to WORLD_IR_VERSION ({WORLD_IR_VERSION})"
    );
    assert!(
        rec.requires_runtime_eval,
        "recompiled dynamic EJS entry must have requires_runtime_eval == true"
    );
    assert!(
        rec.core_card
            .contains("[动态 EJS 模板：需运行时按当前状态求值]"),
        "recompiled v6 core_card must emit safe runtime marker: {}",
        rec.core_card
    );
    assert!(
        !rec.core_card.contains("LEAKED_V5_BRANCH_SUMMARY")
            && !rec.core_card.contains("V5_GUARDED_BRANCH_A_SECRET")
            && !rec.core_card.contains("V5_GUARDED_BRANCH_B_SECRET"),
        "recompiled v6 core_card must eliminate stale v5 leaked branch summaries: {}",
        rec.core_card
    );

    let persisted_units = compiler_repo
        .list_compiled_units(&["旧v5缓存书".to_string()])
        .await
        .unwrap();
    assert!(!persisted_units.is_empty());
    for unit in &persisted_units {
        assert!(
            unit.requires_runtime_eval,
            "every recompiled v6 unit must enforce requires_runtime_eval=true: {}",
            unit.unit_id
        );
        assert!(
            !unit.compact_text.contains("LEAKED_V5_BRANCH_SUMMARY")
                && !unit.compact_text.contains("V5_GUARDED_BRANCH_A_SECRET")
                && !unit.compact_text.contains("V5_GUARDED_BRANCH_B_SECRET"),
            "recompiled v6 unit compact_text must eliminate leaked branch summaries: {}",
            unit.compact_text
        );
    }

    assert!(
        res.brief.text.is_empty(),
        "without runtime evaluator, recompiled dynamic EJS entry must not emit leaked summary: {}",
        res.brief.text
    );
    assert!(res.admitted_entry_keys.is_empty());
    assert!(
        res.trace.blocked_guarded_predicates.iter().any(|b| {
            b.contains("旧v5缓存书#960") && b.contains("unevaluated_dynamic_ejs_requires_runtime")
        }),
        "expected unevaluated_dynamic_ejs_requires_runtime trace entry: {:?}",
        res.trace.blocked_guarded_predicates
    );
}

// ============================================================================
// IR vNext.6 Anti-Hardcoding & Full-First Architecture Regression Tests
// ============================================================================

struct FixedOutputDynamicEvaluator {
    output: String,
}

#[async_trait]
impl WorldEntryRuntimeEvaluator for FixedOutputDynamicEvaluator {
    async fn evaluate_entry(&self, _entry: &WorldEntry) -> Result<String, ApplicationError> {
        Ok(self.output.clone())
    }
}

#[tokio::test]
async fn v6_large_dynamic_ejs_and_verbatim_pass_untruncated_above_900_tokens() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let dynamic_body_body =
        "【星穹密令动态条款】当星门阵列处于开启状态时，所有驻港舰长须依次核验轨道识别码、跃迁燃料配额与紧急返航坐标，并将详细巡检日志同步至星区总署备案。".repeat(30);
    let large_dynamic_rendered =
        format!("{dynamic_body_body}\n末尾校验签名：V6_DYNAMIC_EJS_TAIL_1600_INTACT");
    let dynamic_tokens = estimate_tokens_fast(&large_dynamic_rendered);
    assert!(
        dynamic_tokens >= 1400,
        "fixture dynamic EJS rendered output must be ~1600 tokens (> 900), got {dynamic_tokens}"
    );

    let dynamic_entry = make_entry(
        "无截断回归书",
        1,
        "星穹密令",
        &["星穹密令"],
        "<% if (getvar('decree_active')) { %>星穹密令动态正文<% } %>",
        false,
    );

    let static_body_prefix =
        "【黑曜档案完整卷宗】记录第一纪元边疆要塞的补给航线、矿石精炼比例、护盾阵列校准参数与各中队换防细则，正文不可省略任何关键数值与编号。".repeat(28);
    let large_static_content =
        format!("{static_body_prefix}\n末尾编号校验：V6_STATIC_VERBATIM_TAIL_1500_INTACT");
    let static_tokens = estimate_tokens_fast(&large_static_content);
    assert!(
        static_tokens >= 1300,
        "fixture static verbatim span must be ~1500 tokens (> 900), got {static_tokens}"
    );

    let static_entry = make_entry(
        "无截断回归书",
        2,
        "黑曜档案",
        &["黑曜档案"],
        &large_static_content,
        false,
    );

    wi_repo
        .put_book(
            "无截断回归书",
            1,
            vec![dynamic_entry.clone(), static_entry.clone()],
        )
        .await;

    // Seed single ~1,500-token verbatim span for `黑曜档案` and standard dynamic IR for `星穹密令`
    // so both exceed the legacy 900-token single-span truncation ceiling directly.
    let dynamic_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "无截断回归书".to_string(),
            uid: 1,
            content_sha256: dynamic_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&dynamic_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::Executable,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "[动态 EJS 模板：需运行时按当前状态求值] 星穹密令".to_string(),
            disambiguation_hints: vec!["星穹密令".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: true,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "无截断回归书#1#u00:core".to_string(),
            book_name: "无截断回归书".to_string(),
            uid: 1,
            content_sha256: dynamic_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "星穹密令".to_string(),
            compact_text: "[动态 EJS 模板：需运行时按当前状态求值] 星穹密令".to_string(),
            activation_condition: "提及星穹密令时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["星穹密令".to_string()],
            byte_start: 0,
            byte_end: dynamic_entry.content.len(),
            token_count: dynamic_entry.token_count,
            requires_runtime_eval: true,
        }],
        triples: Vec::new(),
    };
    let static_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "无截断回归书".to_string(),
            uid: 2,
            content_sha256: static_entry.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&static_entry),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "黑曜档案简略摘要。".to_string(),
            disambiguation_hints: vec!["黑曜档案".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "无截断回归书#2#u00:core".to_string(),
            book_name: "无截断回归书".to_string(),
            uid: 2,
            content_sha256: static_entry.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "黑曜档案".to_string(),
            compact_text: "黑曜档案简略摘要（省略末尾校验码）。".to_string(),
            activation_condition: "提及黑曜档案时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["黑曜档案".to_string()],
            byte_start: 0,
            byte_end: large_static_content.len(),
            token_count: static_tokens,
            requires_runtime_eval: false,
        }],
        triples: Vec::new(),
    };
    let manifest = CompiledBookManifest {
        book_name: "无截断回归书".to_string(),
        book_revision: 1,
        book_role: "character_and_lore_worldbook".to_string(),
        domain_summary: "大型动态 EJS 与大型原文切片无 900-token 腰斩回归测试".to_string(),
        skill_slots: Vec::new(),
        entity_count: 1,
        compiled_entry_count: 2,
        updated_at_ms: 1_700_000_000_000,
    };
    compiler_repo
        .upsert_compiled_book_bundles(vec![dynamic_bundle, static_bundle], Some(manifest))
        .await
        .expect("seed large dynamic + static bundles succeeds");

    let evaluator = FixedOutputDynamicEvaluator {
        output: large_dynamic_rendered,
    };
    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    let res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "无截断回归书".to_string())],
                user_input: "请出示星穹密令并核对黑曜档案的末尾编号。".to_string(),
                token_budget: 6_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
            Some(&evaluator),
        )
        .await
        .expect("large dynamic + verbatim plan succeeds");

    assert!(
        res.brief.text.contains("V6_DYNAMIC_EJS_TAIL_1600_INTACT"),
        "~1600-token dynamic EJS output must pass 100% untruncated above legacy 900-token cap: len={}",
        res.brief.text.len()
    );
    assert!(
        res.brief
            .text
            .contains("V6_STATIC_VERBATIM_TAIL_1500_INTACT"),
        "~1500-token static verbatim span must pass 100% untruncated above legacy 900-token cap: len={}",
        res.brief.text.len()
    );
    assert!(
        res.trace
            .verbatim_spans_fetched
            .contains(&"无截断回归书#2#u00:core".to_string()),
        "static large span must be fetched via verbatim closure: {:?}",
        res.trace.verbatim_spans_fetched
    );
    assert!(
        res.brief.estimated_tokens > 2_500 && res.brief.estimated_tokens <= 6_000,
        "rendered brief tokens must preserve full content within 6000 ceiling, got {}",
        res.brief.estimated_tokens
    );
}

#[tokio::test]
async fn v6_full_first_hydration_exceeds_six_spans_when_budget_allows_and_degrades_when_tight() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut entries = Vec::with_capacity(10);
    let mut query_mentions = Vec::with_capacity(10);
    for idx in 1..=10_i64 {
        let name = format!("星舰档案{idx:02}");
        let body = format!(
            "{name}核心卷宗：{}末尾专属校准印记「V6_FF_TAIL_{idx:02}」。",
            format!("记录第{idx:02}号星舰的反应堆输出曲线、装甲合金配方与舰桥应急协议细则。")
                .repeat(12)
        );
        let entry = make_entry("全量优先书", idx, &name, &[&name], &body, false);
        assert!(
            entry.token_count >= 350 && entry.token_count <= 600,
            "entry #{idx} should be ~400 tokens (single compressed unit <= 650), got {}",
            entry.token_count
        );
        entries.push(entry);
        query_mentions.push(name);
    }

    wi_repo.put_book("全量优先书", 1, entries).await;
    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    service
        .compile_books(
            &["全量优先书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile 10 compressed entries succeeds");

    // Verify all 10 entries compiled into compressed single units whose compact_text omits the tail.
    let compiled_units = compiler_repo
        .list_compiled_units(&["全量优先书".to_string()])
        .await
        .unwrap();
    assert_eq!(compiled_units.len(), 10);
    for unit in &compiled_units {
        assert!(
            !unit.compact_text.contains("V6_FF_TAIL_"),
            "fixture compact_text for {} must be compressed and omit tail marker",
            unit.unit_id
        );
    }

    let user_input = format!("请依次调取{}的完整卷宗。", query_mentions.join("、"));

    // 1. Generous budget (8,000): Full-First hydrates > 6 spans (all 10) at LoD-0 verbatim.
    let generous_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "全量优先书".to_string())],
                user_input: user_input.clone(),
                token_budget: 8_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("generous full-first plan succeeds");

    assert!(
        generous_res.trace.verbatim_spans_fetched.len() > 6,
        "Full-First under budget=8000 must break old MAX_VERBATIM_SPANS=6 cap, got {}",
        generous_res.trace.verbatim_spans_fetched.len()
    );
    assert_eq!(
        generous_res.trace.verbatim_spans_fetched.len(),
        10,
        "all 10 compressed entries should hydrate at LoD-0 under budget=8000: {:?}",
        generous_res.trace.verbatim_spans_fetched
    );
    for idx in 1..=10 {
        let marker = format!("V6_FF_TAIL_{idx:02}");
        assert!(
            generous_res.brief.text.contains(&marker),
            "generous budget must include verbatim tail {marker}"
        );
    }
    assert_eq!(generous_res.trace.degraded_to_compact_count, 0);
    assert_eq!(generous_res.trace.degraded_to_pointer_count, 0);
    assert!(generous_res.brief.estimated_tokens <= 8_000);

    // 2. Tight budget (1,400): smoothly triggers LoD degradation and strictly respects <= 1,400.
    let tight_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "全量优先书".to_string())],
                user_input,
                token_budget: 1_400,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("tight full-first plan succeeds");

    assert!(
        tight_res.brief.estimated_tokens <= 1_400 && tight_res.trace.brief_tokens <= 1_400,
        "tight budget must strictly stay <= 1400 tokens, got brief={} trace={}",
        tight_res.brief.estimated_tokens,
        tight_res.trace.brief_tokens
    );
    assert!(
        tight_res.trace.degraded_to_compact_count > 0
            || tight_res.trace.degraded_to_pointer_count > 0,
        "tight budget (1400) must smoothly degrade hydrated LoD-0 spans to LoD-1/LoD-2: {:?}",
        tight_res.brief
    );
    assert!(
        !tight_res.brief.included_unit_ids.is_empty(),
        "tight budget must still retain degraded units instead of returning empty brief"
    );
}

#[tokio::test]
async fn v6_large_budget_adaptive_slate_breaks_26_unit_ceiling_and_elastic_exceeds_16000() {
    use super::planner::{AdaptiveSlateLimits, resolve_effective_token_budget};

    // Elastic budget breaks legacy 16,000 cap directly on 128k context windows.
    assert_eq!(
        resolve_effective_token_budget(None, 0, Some(128_000)),
        38_400
    );
    assert_eq!(AdaptiveSlateLimits::for_budget(4_000).candidate_slate, 26);
    assert!(
        AdaptiveSlateLimits::for_budget(32_000).candidate_slate > 35,
        "AdaptiveSlateLimits::for_budget(32_000) must scale well beyond 26"
    );

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut entries = Vec::with_capacity(35);
    let mut mentions = Vec::with_capacity(35);
    for idx in 1..=35_i64 {
        let name = format!("秘境星标{idx:02}");
        let content = format!(
            "{name}是星海古道第{idx:02}号灯塔遗迹，铭刻着独立航标坐标与古老守护誓词「V6_SLATE_ITEM_{idx:02}」。"
        );
        entries.push(make_entry(
            "大窗弹性书",
            idx,
            &name,
            &[&name],
            &content,
            false,
        ));
        mentions.push(name);
    }
    wi_repo.put_book("大窗弹性书", 1, entries).await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let user_input = format!("请完整列出{}的坐标信息。", mentions.join("、"));

    let large_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "大窗弹性书".to_string())],
                user_input: user_input.clone(),
                token_budget: 32_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("large budget 35-item plan succeeds");

    assert!(
        large_res.trace.candidate_unit_count > 26,
        "candidate slate must break legacy 26-unit cap at budget=32000, got {}",
        large_res.trace.candidate_unit_count
    );
    assert!(
        large_res.brief.included_unit_ids.len() > 26,
        "admitted units must exceed 26 at budget=32000, got {}",
        large_res.brief.included_unit_ids.len()
    );
    assert_eq!(
        large_res.brief.included_unit_ids.len(),
        35,
        "all 35 high-relevance entries should be admitted at budget=32000"
    );
    for idx in 1..=35 {
        let marker = format!("V6_SLATE_ITEM_{idx:02}");
        assert!(
            large_res.brief.text.contains(&marker),
            "missing admitted marker {marker}"
        );
    }

    let elastic_128k_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "大窗弹性书".to_string())],
                user_input,
                token_budget: 0,
                available_context_tokens: Some(128_000),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("128k elastic plan succeeds");
    assert_eq!(elastic_128k_res.trace.effective_token_ceiling, 38_400);
    assert_eq!(elastic_128k_res.brief.included_unit_ids.len(), 35);
}

#[tokio::test]
async fn v6_domain_agnostic_cooccurrence_gate_handles_cthulhu_and_english_dnd_without_hardcoded_cues()
 {
    use super::planner::is_high_specificity_sensory_key;

    assert!(is_high_specificity_sensory_key("不可名状低语", 1, 20));
    assert!(is_high_specificity_sensory_key("eldritch whisper", 1, 20));
    assert!(!is_high_specificity_sensory_key("手", 1, 20));
    assert!(!is_high_specificity_sensory_key("room", 1, 20));

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let coc_charter = make_entry(
        "克苏鲁理智氛围描写书",
        1,
        "理智氛围描写 · 核心总纲",
        &[],
        "【氛围描写总纲】刻画克苏鲁神话调查员直面异常时的压迫、寒意与认知失调「V6_COC_CHARTER」。",
        true,
    );
    let coc_module = make_entry(
        "克苏鲁理智氛围描写书",
        2,
        "氛围描写：深海低语与非欧几何",
        &["不可名状低语", "非欧几何", "深海黏液"],
        "【氛围描写·深海低语】放大耳畔不可名状低语、潮湿腥气与非欧几何走廊造成的眩晕感「V6_COC_MODULE」。",
        false,
    );

    let dnd_charter = make_entry(
        "Dungeon Atmosphere Sensory Guide",
        1,
        "Atmosphere Sensory Charter",
        &[],
        "[Sensory Atmosphere Charter] Emphasize stone echo, damp masonry, and wavering shadows in dungeon delves [V6_DND_CHARTER].",
        true,
    );
    let dnd_module = make_entry(
        "Dungeon Atmosphere Sensory Guide",
        2,
        "Sensory Atmosphere: Crypt Torchlight & Spectral Draft",
        &["spectral draft", "crypt", "torchlight"],
        "[Sensory Atmosphere: Crypt] Describe flickering torchlight across ancient crypt reliefs and chilling drafts [V6_DND_MODULE].",
        false,
    );

    wi_repo
        .put_book("克苏鲁理智氛围描写书", 1, vec![coc_charter, coc_module])
        .await;
    wi_repo
        .put_book(
            "Dungeon Atmosphere Sensory Guide",
            1,
            vec![dnd_charter, dnd_module],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let books = vec![
        (WorldBookScope::Global, "克苏鲁理智氛围描写书".to_string()),
        (
            WorldBookScope::Global,
            "Dungeon Atmosphere Sensory Guide".to_string(),
        ),
    ];

    // 1. Unrelated everyday prompts (ZH & EN): zero false positives from either book.
    for unrelated in [
        "我们去图书馆借了几本历史书，顺便在街角买了热茶。",
        "The merchant sells fresh apples and bread at the sunny market square.",
    ] {
        let res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: books.clone(),
                    user_input: unrelated.to_string(),
                    use_llm_reconstructor: false,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("unrelated prompt plan succeeds");
        assert!(
            res.brief.included_unit_ids.is_empty(),
            "unrelated prompt `{unrelated}` must emit 0 sensory units, got {:?}",
            res.brief.included_unit_ids
        );
        assert!(
            !res.brief.text.contains("V6_COC_") && !res.brief.text.contains("V6_DND_"),
            "unrelated prompt `{unrelated}` must leak zero sensory text: {}",
            res.brief.text
        );
    }

    // 2. Cthulhu high-specificity key wakes ONLY the Cthulhu atmosphere book.
    let coc_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: books.clone(),
                user_input: "调查员推开石门，耳边骤然响起不可名状低语，冷汗顺着脊背滑落。"
                    .to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("cthulhu prompt plan succeeds");
    assert!(
        coc_res.brief.text.contains("V6_COC_MODULE")
            && coc_res.brief.text.contains("V6_COC_CHARTER"),
        "Cthulhu high-specificity key must wake Cthulhu module + charter: {}",
        coc_res.brief.text
    );
    assert!(
        !coc_res.brief.text.contains("V6_DND_"),
        "Cthulhu turn must not leak unrelated D&D book: {}",
        coc_res.brief.text
    );

    // 3. English D&D book-local co-occurrence (`crypt` + `torchlight`) wakes ONLY the D&D book.
    let dnd_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: books,
                user_input:
                    "Our party enters the damp crypt as the flickering torchlight reveals ancient carvings."
                        .to_string(),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("dnd cooccurrence prompt plan succeeds");
    assert!(
        dnd_res.brief.text.contains("V6_DND_MODULE")
            && dnd_res.brief.text.contains("V6_DND_CHARTER"),
        "English D&D multi-term co-occurrence (`crypt` + `torchlight`) must wake D&D module + charter: {}",
        dnd_res.brief.text
    );
    assert!(
        !dnd_res.brief.text.contains("V6_COC_"),
        "D&D turn must not leak unrelated Cthulhu book: {}",
        dnd_res.brief.text
    );
}

#[tokio::test]
async fn v6_mandatory_constraints_primacy_placement_and_generic_cross_reference_hydration() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let override_anchor = make_entry(
        "星穹人物设定集",
        1,
        "[强调] 阿斯特拉强覆写锚定",
        &[],
        "【每回合强制输出契约】严禁使用旧版外部印象；凡涉及阿斯特拉的身份、外貌与阵营，请以[角色]:阿斯特拉中的信息为准「V6_MANDATORY_OVERRIDE_ANCHOR」。",
        true,
    );
    // Intentionally omit `"阿斯特拉"` from `keys` so recall must rely on generic `[角色]:阿斯特拉`
    // cross-reference hydration from the active `turn_contract`!
    let astra_profile = make_entry(
        "星穹人物设定集",
        2,
        "[角色]:阿斯特拉",
        &["星轨秘钥"],
        "角色档案：银发金瞳的星象观测官，手持黄铜浑仪，隶属星穹议会「V6_ASTRA_LINKED_PROFILE_FULL」。",
        false,
    );
    let hall_fact = make_entry(
        "星穹人物设定集",
        3,
        "星港大厅",
        &["星港大厅"],
        "星港大厅是星舰停泊枢纽与补给集散中心，穹顶由透明星晶构筑「V6_WORLD_FACT_HALL」。",
        false,
    );
    let chart_rule = make_entry(
        "星穹人物设定集",
        4,
        "玩法机制：星图推演",
        &["星图推演"],
        "【玩法机制】进行星图推演时投掷2d6并检定星轨偏移值，大失败时星盘过载冷却一回合「V6_CRAFT_RULE_CHART」。",
        false,
    );

    wi_repo
        .put_book(
            "星穹人物设定集",
            1,
            vec![override_anchor, astra_profile, hall_fact, chart_rule],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "星穹人物设定集".to_string())],
                user_input: "我们在星港大厅遇见了阿斯特拉，准备开始星图推演。".to_string(),
                token_budget: 4_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("mandatory constraints + cross-reference plan succeeds");

    let text = &res.brief.text;
    let mandatory_pos = text
        .find("<mandatory_constraints>")
        .expect("<mandatory_constraints> section must exist");
    let chars_pos = text
        .find("<present_characters>")
        .expect("<present_characters> section must exist");
    let facts_pos = text
        .find("<active_world_facts>")
        .expect("<active_world_facts> section must exist");
    let craft_pos = text
        .find("<scene_craft_and_rules>")
        .expect("<scene_craft_and_rules> section must exist");

    assert!(
        mandatory_pos < chars_pos && mandatory_pos < facts_pos && mandatory_pos < craft_pos,
        "<mandatory_constraints> must occupy top primacy position before all other sections: {text}"
    );
    assert!(
        text.contains("V6_MANDATORY_OVERRIDE_ANCHOR"),
        "override anchor text must appear in <mandatory_constraints>: {text}"
    );
    assert!(
        text.contains("V6_ASTRA_LINKED_PROFILE_FULL")
            && res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("星穹人物设定集#2#")),
        "generic `[角色]:阿斯特拉` cross-reference must automatically hydrate and admit #2: ids={:?}\n{text}",
        res.brief.included_unit_ids
    );
    assert!(text.contains("V6_WORLD_FACT_HALL"));
    assert!(text.contains("V6_CRAFT_RULE_CHART"));
}

#[tokio::test]
async fn v6_large_irrelevant_constant_encyclopedia_suppressed_in_unrelated_turn_and_recalled_when_relevant()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let large_encyclopedia_body = format!(
        "## 古王国铸币法\n{}\n\n## 古王国盐税沿革\n{}\n百科校验标记「V6_LARGE_ENCYCLOPEDIA_900」。",
        "古王国铸币法详细记载银币成色标准、皇家造币厂印模防伪工艺与边境钱庄兑换折算率。".repeat(16),
        "古王国盐税沿革详述三百年间盐场专卖配额、官船押运章程与各地盐政司年终核账条款。".repeat(16),
    );
    let encyclopedia = make_entry(
        "王国常驻百科书",
        1,
        "古王国历代铸币与盐税百科全书",
        &["铸币法", "古王国盐税"],
        &large_encyclopedia_body,
        true,
    );
    assert!(
        encyclopedia.token_count >= 800,
        "fixture large constant encyclopedia must be ~900 tokens (> 450), got {}",
        encyclopedia.token_count
    );

    let lilith = make_entry(
        "王国常驻百科书",
        2,
        "莉莉丝",
        &["莉莉丝"],
        "角色档案：莉莉丝是港口面包房的年轻学徒，每天清晨烤制海盐可颂并招呼熟客「V6_DAILY_LILITH」。",
        false,
    );

    wi_repo
        .put_book("王国常驻百科书", 1, vec![encyclopedia, lilith])
        .await;
    let service = WorldCompilerService::new(wi_repo, compiler_repo);

    // 1. Unrelated daily turn: > 450-token non-contract constant encyclopedia must be suppressed.
    let unrelated_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "王国常驻百科书".to_string())],
                user_input: "清晨我走进港口面包房，向莉莉丝买了一只刚出炉的可颂。".to_string(),
                token_budget: 6_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("unrelated daily turn plan succeeds");

    assert!(
        unrelated_res.brief.text.contains("V6_DAILY_LILITH"),
        "relevant character 莉莉丝 must be admitted: {}",
        unrelated_res.brief.text
    );
    assert!(
        !unrelated_res
            .brief
            .text
            .contains("V6_LARGE_ENCYCLOPEDIA_900")
            && !unrelated_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("王国常驻百科书#1#")),
        "large (>450 tok) irrelevant constant encyclopedia must be suppressed in unrelated turn: {:?}",
        unrelated_res.brief.included_unit_ids
    );

    // 2. Relevant turn mentioning the encyclopedia topic: recalled completely.
    let relevant_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "王国常驻百科书".to_string())],
                user_input: "请帮我查阅古王国盐税和铸币法的详细规定。".to_string(),
                token_budget: 6_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("relevant encyclopedia turn plan succeeds");

    assert!(
        relevant_res
            .brief
            .text
            .contains("V6_LARGE_ENCYCLOPEDIA_900")
            && relevant_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("王国常驻百科书#1#")),
        "large constant encyclopedia must be recalled in full when topic is relevant: ids={:?}\n{}",
        relevant_res.brief.included_unit_ids,
        relevant_res.brief.text
    );
}

#[tokio::test]
async fn v6_global_constant_mechanics_never_pollute_unrelated_turn_and_adaptive_slate_stays_high_snr()
 {
    use super::planner::AdaptiveSlateLimits;

    assert!(
        AdaptiveSlateLimits::for_budget(16_000).candidate_slate > 100,
        "budget=16_000 must open adaptive expansion slots beyond 26"
    );

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // 1. 15 unrelated Global constant `gameplay_mechanics` entries (including mundane words like
    //    `房间`/`雨夜`/`声音` in body text so weak grazing FTS cannot sneak them through either)
    //    plus 2 Global constant `style_rule` entries.
    let mut global_mech_entries = Vec::with_capacity(17);
    for idx in 1..=15_i64 {
        let content = format!(
            "【玩法机制·异界试炼法则{idx:02}】触发星穹秘境第{idx:02}号禁忌检定时投掷2d10，\
             若判定失败则在房间与雨夜的微弱声音中扣除三点灵契值并触发反噬结算「GLOBAL_MECH_LEAK_{idx:02}」。"
        );
        global_mech_entries.push(make_entry(
            "全局异界机制书",
            idx,
            &format!("玩法机制：异界试炼法则{idx:02}"),
            &[&format!("异界试炼{idx:02}")],
            &content,
            true,
        ));
    }
    for idx in 16..=17_i64 {
        let content = format!(
            "【文风规范·古韵叙事法{idx:02}】所有对白与旁白必须使用半文言古风句式与骈散结合韵律「GLOBAL_STYLE_LEAK_{idx:02}」。"
        );
        global_mech_entries.push(make_entry(
            "全局异界机制书",
            idx,
            &format!("文风规范：古韵叙事法{idx:02}"),
            &[&format!("古韵文风{idx:02}")],
            &content,
            true,
        ));
    }
    wi_repo
        .put_book("全局异界机制书", 1, global_mech_entries)
        .await;

    // 2. 20 low-score irrelevant entries (mix of small constant background blurbs and non-constant
    //    entries with only a single everyday grazing word like `雨夜`/`房间`).
    let mut noise_entries = Vec::with_capacity(20);
    for idx in 1..=20_i64 {
        let is_const = idx <= 12;
        let content = if is_const {
            format!(
                "无关背景档案{idx:02}：南极冰原第{idx:02}号气象观察站例行轮换记录，登记了雨夜房间的气压读数「LOW_NOISE_LEAK_{idx:02}」。"
            )
        } else {
            format!(
                "无关外围组织{idx:02}：远东商队第{idx:02}支分队曾在雨夜经过边境客栈房间歇脚「LOW_NOISE_LEAK_{idx:02}」。"
            )
        };
        noise_entries.push(make_entry(
            "外围背景杂录",
            idx,
            &format!("外围背景杂项{idx:02}"),
            &[&format!("远东杂项{idx:02}")],
            &content,
            is_const,
        ));
    }
    wi_repo.put_book("外围背景杂录", 1, noise_entries).await;

    // 3. 3 genuinely high-relevance Local (Character-scope) lore/character entries with full bodies.
    let local_entries = vec![
        make_entry(
            "角色专属设定书",
            1,
            "塞蕾娜",
            &["塞蕾娜"],
            &format!(
                "角色档案：塞蕾娜是港口灯塔守望者，擅长在暴雨夜校准雾号铜钟并调配姜茶「LOCAL_HIGH_REL_FULL_01」。{}",
                "她总是随身携带黄铜怀表与防水航海日志，逐小时记录海峡风向与潮汐落差。".repeat(4)
            ),
            false,
        ),
        make_entry(
            "角色专属设定书",
            2,
            "雾港旧灯塔",
            &["雾港旧灯塔"],
            &format!(
                "地点档案：雾港旧灯塔矗立在玄武岩岬角尽头，三楼值班室设有红砖壁炉与铜制信号灯盘「LOCAL_HIGH_REL_FULL_02」。{}",
                "灯塔底层石阶常年被海雾浸润，暴雨来袭时能远望整片锚地泊位灯火。".repeat(4)
            ),
            false,
        ),
        make_entry(
            "角色专属设定书",
            3,
            "海潮信标日志",
            &["海潮信标日志"],
            &format!(
                "物品档案：海潮信标日志扉页刻有编号「LIGHTHOUSE-77」，记载旧航道暗礁坐标与应急信号灯码「LOCAL_HIGH_REL_FULL_03」。{}",
                "日志末页附有历任守塔人亲笔签名的暴风预警规程与联络暗号对照表。".repeat(4)
            ),
            false,
        ),
    ];
    wi_repo.put_book("角色专属设定书", 1, local_entries).await;

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo);
    let scoped_books = vec![
        (WorldBookScope::Character, "角色专属设定书".to_string()),
        (WorldBookScope::Global, "全局异界机制书".to_string()),
        (WorldBookScope::Global, "外围背景杂录".to_string()),
    ];
    let daily_input =
        "雨夜我走进雾港旧灯塔的房间，听着窗外声音，向塞蕾娜借阅海潮信标日志核对航道。".to_string();

    // Path A: Deterministic local planner at budget=16_000.
    let local_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: scoped_books.clone(),
                user_input: daily_input.clone(),
                token_budget: 16_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("large budget daily turn local plan succeeds");

    assert!(
        local_res.trace.candidate_unit_count <= 26,
        "candidate slate must stay lean (<= 26) instead of filling expansion slots with noise, got {}",
        local_res.trace.candidate_unit_count
    );
    assert_eq!(
        local_res.brief.included_unit_ids.len(),
        3,
        "ONLY the 3 high-relevance Local units should be admitted, got {:?}",
        local_res.brief.included_unit_ids
    );
    for marker in [
        "LOCAL_HIGH_REL_FULL_01",
        "LOCAL_HIGH_REL_FULL_02",
        "LOCAL_HIGH_REL_FULL_03",
        "LIGHTHOUSE-77",
        "联络暗号对照表",
    ] {
        assert!(
            local_res.brief.text.contains(marker),
            "high-relevance Local entry verbatim content `{marker}` must appear in <scene_brief>: {}",
            local_res.brief.text
        );
    }
    assert!(
        !local_res.brief.text.contains("GLOBAL_MECH_LEAK_")
            && !local_res.brief.text.contains("GLOBAL_STYLE_LEAK_")
            && !local_res.brief.text.contains("LOW_NOISE_LEAK_"),
        "zero irrelevant Global mechanics/style or low-score noise may leak into <scene_brief>: {}",
        local_res.brief.text
    );

    // Path B: LLM Reconstructor candidate slate inspection at budget=16_000.
    let captured_slate = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured_clone = Arc::clone(&captured_slate);
    let inspect_llm = MockCompilerLlm::new(move |req| {
        let ids = extract_slate_unit_ids(&req.user_prompt);
        *captured_clone.lock().unwrap() = ids.clone();
        let local_ids: Vec<String> = ids
            .into_iter()
            .filter(|id| id.starts_with("角色专属设定书#"))
            .collect();
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": local_ids,
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 420,
            completion_tokens: 55,
        })
    });

    let llm_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: scoped_books.clone(),
                user_input: daily_input,
                token_budget: 16_000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&inspect_llm),
        )
        .await
        .expect("large budget daily turn llm plan succeeds");

    let slate_ids = captured_slate.lock().unwrap().clone();
    assert!(
        slate_ids.len() <= 26,
        "LLM Reconstructor slate must stay lean (<= 26), got {}: {slate_ids:?}",
        slate_ids.len()
    );
    assert!(
        !slate_ids.iter().any(|id| id.starts_with("全局异界机制书#")),
        "zero irrelevant Global constant mechanics/style entries may enter LLM Reconstructor slate: {slate_ids:?}"
    );
    assert_eq!(llm_res.brief.included_unit_ids.len(), 3);

    // Path C: Positive control — explicitly invoking Global mechanics #07 recalls ONLY #07 cleanly.
    let explicit_mech_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: scoped_books.clone(),
                user_input: "塞蕾娜在雾港旧灯塔启动异界试炼07，请按规则判定。".to_string(),
                token_budget: 16_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("explicit global mechanics turn succeeds");
    assert!(
        explicit_mech_res.brief.text.contains("GLOBAL_MECH_LEAK_07"),
        "explicitly triggered Global mechanics #07 must still activate: {}",
        explicit_mech_res.brief.text
    );
    assert!(
        !explicit_mech_res.brief.text.contains("GLOBAL_MECH_LEAK_01")
            && !explicit_mech_res.brief.text.contains("GLOBAL_STYLE_LEAK_"),
        "unrelated sibling Global mechanics/style entries must remain blocked: {}",
        explicit_mech_res.brief.text
    );

    // Path D: Even with 35 low-score grazing/constant noise entries at budget=16_000
    // (limits.candidate_slate=114), adaptive expansion slots 27..=114 refuse weak noise so
    // candidate_unit_count remains capped at <= 26 with 0 noise leakage.
    let mut heavy_noise = Vec::with_capacity(35);
    for idx in 1..=35_i64 {
        heavy_noise.push(make_entry(
            "外围背景杂录",
            idx,
            &format!("外围背景杂项{idx:02}"),
            &[&format!("远东杂项{idx:02}")],
            &format!(
                "无关背景档案{idx:02}：南极冰原第{idx:02}号观测站例行轮换记录，登记了雨夜房间的气压读数「LOW_NOISE_LEAK_{idx:02}」。"
            ),
            idx <= 25,
        ));
    }
    wi_repo.put_book("外围背景杂录", 2, heavy_noise).await;

    let heavy_noise_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books,
                user_input:
                    "雨夜我走进雾港旧灯塔的房间，听着窗外声音，向塞蕾娜借阅海潮信标日志核对航道。"
                        .to_string(),
                token_budget: 16_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("heavy noise expansion-slot cap plan succeeds");
    assert!(
        heavy_noise_res.trace.candidate_unit_count <= 26,
        "adaptive expansion slots 27..=114 must refuse weak grazing/constant noise, got {}",
        heavy_noise_res.trace.candidate_unit_count
    );
    assert_eq!(heavy_noise_res.brief.included_unit_ids.len(), 3);
    assert!(!heavy_noise_res.brief.text.contains("LOW_NOISE_LEAK_"));
    assert!(!heavy_noise_res.brief.text.contains("GLOBAL_MECH_LEAK_"));
}

#[tokio::test]
async fn v6_strong_specific_sensory_book_suppresses_weak_cooccurrence_rival_book() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Book A (brand-new genre): crystalline-wing sensory engine with high-specificity domain keys.
    let book_a_charter = make_entry(
        "晶穹羽翼感官引擎",
        1,
        "晶穹羽翼感官引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】以折射光晕、晶质共振与羽脉温差层次刻画晶穹羽翼感官细节「V6_SENSORY_A_CHARTER」。",
        true,
    );
    let book_a_module = make_entry(
        "晶穹羽翼感官引擎",
        2,
        "感官描写：晶化鳞甲与共鸣羽翼",
        &["晶化鳞甲", "共鸣羽翼", "星辉羽脉"],
        "【五感描写引擎·共鸣羽翼】放大晶化鳞甲边缘冷光、共鸣羽翼高频振颤与星辉羽脉微烫质感「V6_SENSORY_A_MODULE」。",
        false,
    );

    // Book B (brand-new genre): wrist/fabric tactile sensory engine with everyday body-part word
    // (`手腕`) + generic sensory cue (`湿滑`/`触感`) that could otherwise graze via co-occurrence.
    let book_b_charter = make_entry(
        "腕饰与织物触感还原引擎",
        1,
        "腕饰与织物触感还原引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】围绕手腕线条、缎带袖口与湿滑触感还原织物层次「V6_SENSORY_B_CHARTER」。",
        true,
    );
    let book_b_module = make_entry(
        "腕饰与织物触感还原引擎",
        2,
        "感官描写：手腕湿滑触感特写",
        &["手腕", "缎带袖口"],
        "【五感描写引擎·手腕湿滑】细致描绘手腕与缎带袖口处湿滑微凉的贴合触感与织物起伏「V6_SENSORY_B_MODULE」。",
        false,
    );

    wi_repo
        .put_book("晶穹羽翼感官引擎", 1, vec![book_a_charter, book_a_module])
        .await;
    wi_repo
        .put_book(
            "腕饰与织物触感还原引擎",
            1,
            vec![book_b_charter, book_b_module],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let scoped_books = vec![
        (WorldBookScope::Global, "晶穹羽翼感官引擎".to_string()),
        (WorldBookScope::Global, "腕饰与织物触感还原引擎".to_string()),
    ];

    // 1. Strong specific hits on Book A (`共鸣羽翼`/`晶化鳞甲`/`星辉羽脉`) alongside everyday body
    //    part (`手腕`) + generic sensory cue (`湿滑`/`触感`): ONLY Book A enters, Book B has 0 leak!
    for prompt in [
        "展开共鸣羽翼，晶化鳞甲的星辉羽脉擦过她的手腕，表面泛着湿滑微光。",
        "请细描共鸣羽翼与晶化鳞甲掠过手腕时留下的湿滑冰凉触感。",
    ] {
        let res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: scoped_books.clone(),
                    user_input: prompt.to_string(),
                    token_budget: 9_600,
                    use_llm_reconstructor: false,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("strong specific sensory plan succeeds");

        assert!(
            res.brief.text.contains("V6_SENSORY_A_MODULE")
                && res.brief.text.contains("V6_SENSORY_A_CHARTER"),
            "Book A (strong specific keys) must enter with module + charter for `{prompt}`: {}",
            res.brief.text
        );
        assert!(
            !res.brief.text.contains("V6_SENSORY_B_")
                && !res
                    .brief
                    .included_unit_ids
                    .iter()
                    .any(|id| id.starts_with("腕饰与织物触感还原引擎#")),
            "Book B (weak co-occurrence rival) must have 0 cross-book leakage for `{prompt}`: ids={:?}\n{}",
            res.brief.included_unit_ids,
            res.brief.text
        );
    }

    // Also verify Book B is completely excluded from the LLM Reconstructor candidate slate.
    let captured_slate = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured_clone = Arc::clone(&captured_slate);
    let inspect_llm = MockCompilerLlm::new(move |req| {
        let ids = extract_slate_unit_ids(&req.user_prompt);
        *captured_clone.lock().unwrap() = ids.clone();
        Ok(CompilerLlmResponse {
            text: json!({
                "selected_skills": ids
                    .into_iter()
                    .filter(|id| id.starts_with("晶穹羽翼感官引擎#"))
                    .collect::<Vec<_>>()
            })
            .to_string(),
            prompt_tokens: 200,
            completion_tokens: 40,
        })
    });
    let _ = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: scoped_books.clone(),
                user_input: "展开共鸣羽翼，晶化鳞甲掠过她的手腕，留下一道湿滑冰凉触感。"
                    .to_string(),
                token_budget: 9_600,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&inspect_llm),
        )
        .await
        .expect("llm slate check succeeds");
    let slate_ids = captured_slate.lock().unwrap().clone();
    assert!(
        slate_ids
            .iter()
            .any(|id| id.starts_with("晶穹羽翼感官引擎#")),
        "Book A must appear in candidate slate: {slate_ids:?}"
    );
    assert!(
        !slate_ids
            .iter()
            .any(|id| id.starts_with("腕饰与织物触感还原引擎#")),
        "suppressed weak rival Book B must NOT appear in candidate slate: {slate_ids:?}"
    );

    // 2. Positive control: when Book B itself is the genuinely focused topic (Book A absent),
    //    Book B activates normally with zero Book A leakage.
    let book_b_only_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books,
                user_input: "细描她手腕上的缎带袖口，放大那种湿滑贴合的织物触感。".to_string(),
                token_budget: 9_600,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("book B focused positive control succeeds");
    assert!(
        book_b_only_res.brief.text.contains("V6_SENSORY_B_MODULE")
            && book_b_only_res.brief.text.contains("V6_SENSORY_B_CHARTER"),
        "Book B must still activate cleanly when genuinely focused: {}",
        book_b_only_res.brief.text
    );
    assert!(
        !book_b_only_res.brief.text.contains("V6_SENSORY_A_"),
        "Book A must not leak when Book B is focused: {}",
        book_b_only_res.brief.text
    );
}

// ============================================================================
// IR vNext.6 Round 2 Hardening Regression Tests (P1-01, P1-02, P1-03, P1-04)
// ============================================================================

#[tokio::test]
async fn v6_r2_p1_02_large_candidate_sets_tiny_tokenizer_overflow_evict_minimally_not_bulk_wipe() {
    let budget = 20_000usize;

    // Part A: 32 / 80 / 128 independent admitted unit groups under exact 1 / 10 / 100 token
    // real-tokenizer overflow must converge cleanly (`actual_tokens <= budget`) while evicting
    // only 1~2 lowest-priority groups instead of bulk-wiping `groups.len() - remaining_iters + 1`.
    for (group_count, min_retained) in
        [(32usize, 30usize), (80usize, 74usize), (128usize, 120usize)]
    {
        let book_name = format!("大候选温和收敛书_{group_count}");
        let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
        let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

        let mut entries = Vec::with_capacity(group_count);
        let mut mentions = Vec::with_capacity(group_count);
        for idx in 1..=group_count {
            let name = format!("星轨秘标{idx:03}");
            let content = format!(
                "{name}记载第{idx:03}号星海航道校准参数、脉冲灯塔频率与紧急停靠坐标「R2_P102_{group_count}_{idx:03}」。"
            );
            entries.push(make_entry(
                &book_name,
                idx as i64,
                &name,
                &[&name],
                &content,
                false,
            ));
            mentions.push(name);
        }
        wi_repo.put_book(&book_name, 1, entries).await;

        let service = WorldCompilerService::new(wi_repo, compiler_repo);
        service
            .compile_books(
                std::slice::from_ref(&book_name),
                &CompileBooksOptions::default(),
                None,
            )
            .await
            .expect("compile large candidate book succeeds");

        let user_input = format!("请核对{}的全部校准信息。", mentions.join("、"));
        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Global, book_name.clone())],
            user_input,
            explicit_token_budget: Some(budget),
            use_llm_reconstructor: false,
            enable_atomic_closure: true,
            ..Default::default()
        };

        let baseline = service
            .plan_world_context(&req, None)
            .await
            .expect("baseline plan succeeds");
        assert_eq!(
            baseline.brief.included_unit_ids.len(),
            group_count,
            "baseline must admit all {group_count} independent groups under budget={budget}"
        );
        let baseline_est = baseline.brief.estimated_tokens.max(1);

        for overflow_tok in [1usize, 10usize, 100usize] {
            let target_initial_real = budget + overflow_tok;
            let exact_counter = move |rendered: &str| -> usize {
                let est = estimate_tokens_fast(rendered);
                if est == 0 {
                    0
                } else {
                    ((est as u128).saturating_mul(target_initial_real as u128))
                        .div_ceil(baseline_est as u128) as usize
                }
            };
            let evaluator = TransactionalMockEvaluator::new(
                HashMap::new(),
                |t, _| t.to_string(),
                Some(Box::new(move |rendered| {
                    BriefTokenCount::Exact(exact_counter(rendered))
                })),
            );

            let res = service
                .plan_world_context_with_evaluator(&req, None, Some(&evaluator))
                .await
                .expect("tiny tokenizer overflow convergence succeeds");

            let final_real = exact_counter(&res.brief.text);
            assert!(
                final_real <= budget && res.brief.estimated_tokens <= budget,
                "groups={group_count} overflow={overflow_tok}: final real tokens ({final_real}) / brief tokens ({}) must be <= {budget}",
                res.brief.estimated_tokens
            );
            assert!(
                res.brief.included_unit_ids.len() >= min_retained,
                "groups={group_count} overflow={overflow_tok}: must retain >= {min_retained} groups (no bulk wipe), got {}",
                res.brief.included_unit_ids.len()
            );
            assert!(
                !res.trace
                    .diagnostics
                    .iter()
                    .any(|d| d.contains("convergence_budget_exhausted_failed_closed")),
                "groups={group_count} overflow={overflow_tok}: must converge cleanly without failing closed: {:?}",
                res.trace.diagnostics
            );
        }
    }

    // Part B: 80 compressed LoD-0 verbatim groups overflowing real tokenizer by 100 tokens must
    // prioritize batch LoD-0 -> LoD-1 degradation (NOT blocked by `groups.len() > remaining_iters`)
    // and retain ALL 80 groups admitted!
    let verb_book = "八十组原文降级优先书".to_string();
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let mut verb_entries = Vec::with_capacity(80);
    let mut verb_mentions = Vec::with_capacity(80);
    for idx in 1..=80usize {
        let name = format!("星港卷宗{idx:02}");
        let body = format!(
            "{name}完整卷宗：{}末尾校准编码「R2_VERB_TAIL_{idx:02}」。",
            format!("详述第{idx:02}号星港的反应堆冷却流程、装甲合金配比与航道应急规程细则。")
                .repeat(10)
        );
        verb_entries.push(make_entry(
            &verb_book,
            idx as i64,
            &name,
            &[&name],
            &body,
            false,
        ));
        verb_mentions.push(name);
    }
    wi_repo.put_book(&verb_book, 1, verb_entries).await;

    let verb_service = WorldCompilerService::new(wi_repo, compiler_repo);
    verb_service
        .compile_books(
            std::slice::from_ref(&verb_book),
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile 80 verbatim entries succeeds");

    let verb_budget = 35_000usize;
    let verb_req = PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Global, verb_book)],
        user_input: format!("请调阅{}的详细资料。", verb_mentions.join("、")),
        explicit_token_budget: Some(verb_budget),
        use_llm_reconstructor: false,
        enable_atomic_closure: true,
        ..Default::default()
    };
    let verb_baseline = verb_service
        .plan_world_context(&verb_req, None)
        .await
        .expect("80-verbatim baseline succeeds");
    assert_eq!(verb_baseline.brief.included_unit_ids.len(), 80);
    assert_eq!(verb_baseline.trace.verbatim_spans_fetched.len(), 80);
    let verb_baseline_est = verb_baseline.brief.estimated_tokens.max(1);

    let verb_target_real = verb_budget + 100;
    let verb_counter = move |rendered: &str| -> usize {
        let est = estimate_tokens_fast(rendered);
        if est == 0 {
            0
        } else {
            ((est as u128).saturating_mul(verb_target_real as u128))
                .div_ceil(verb_baseline_est as u128) as usize
        }
    };
    let verb_evaluator = TransactionalMockEvaluator::new(
        HashMap::new(),
        |t, _| t.to_string(),
        Some(Box::new(move |rendered| {
            BriefTokenCount::Exact(verb_counter(rendered))
        })),
    );
    let verb_res = verb_service
        .plan_world_context_with_evaluator(&verb_req, None, Some(&verb_evaluator))
        .await
        .expect("80-verbatim tiny overflow plan succeeds");
    assert!(verb_counter(&verb_res.brief.text) <= verb_budget);
    assert_eq!(
        verb_res.brief.included_unit_ids.len(),
        80,
        "all 80 groups must survive via batch LoD-0 -> LoD-1 verbatim degradation without eviction, got {}",
        verb_res.brief.included_unit_ids.len()
    );
    assert!(
        verb_res.trace.degraded_to_compact_count >= 1
            && verb_res.trace.degraded_to_compact_count <= 5,
        "only minimal lowest-priority verbatim spans should degrade to LoD-1, got {}",
        verb_res.trace.degraded_to_compact_count
    );
}

#[tokio::test]
async fn v6_r2_p1_03_oversized_verbatim_skips_raw_copy_and_oversized_dynamic_ejs_rolls_back_atomically()
 {
    // Part A: Under `budget = 100`, static entry whose `unit.token_count > 100` must skip
    // raw storage fetch & copy (`verbatim_spans_fetched` empty, 0 `get_entries_by_keys` calls)
    // and render directly from its existing LoD-1 `compact_text`.
    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let ir_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());

    let raw_oversized_body = format!(
        "星塔巨卷核心原文：{}末尾不可出现在百字预算中的原文标志「STATIC_RAW_TAIL_OVER_100」。",
        "记录边疆星塔的能源导管参数、护盾矩阵调谐协议与各层防卫编队轮换细则。".repeat(16)
    );
    let oversized_static = make_entry(
        "资源护栏测试书",
        1,
        "星塔巨卷",
        &["星塔巨卷"],
        &raw_oversized_body,
        false,
    );
    assert!(
        oversized_static.token_count > 300,
        "static entry fixture must exceed budget=100, got {}",
        oversized_static.token_count
    );
    wi_repo
        .inner
        .put_book("资源护栏测试书", 1, vec![oversized_static.clone()])
        .await;

    let static_bundle = CompiledEntryBundle {
        entry: CompiledEntryRecord {
            book_name: "资源护栏测试书".to_string(),
            uid: 1,
            content_sha256: oversized_static.content_sha256.clone(),
            input_fingerprint: compute_entry_compile_fingerprint(&oversized_static),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "星塔巨卷简略摘要「STATIC_COMPACT_LOD1_OK」。".to_string(),
            disambiguation_hints: vec!["星塔巨卷".to_string()],
            guarded_external_predicate: None,
            requires_runtime_eval: false,
            compiled_at_ms: 1_700_000_000_000,
        },
        units: vec![CompiledUnit {
            unit_id: "资源护栏测试书#1#u00:core".to_string(),
            book_name: "资源护栏测试书".to_string(),
            uid: 1,
            content_sha256: oversized_static.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "星塔巨卷".to_string(),
            compact_text: "星塔巨卷简略摘要「STATIC_COMPACT_LOD1_OK」。".to_string(),
            activation_condition: "提及星塔巨卷时触发".to_string(),
            termination_condition: String::new(),
            trigger_intents: vec!["星塔巨卷".to_string()],
            byte_start: 0,
            byte_end: raw_oversized_body.len(),
            token_count: oversized_static.token_count,
            requires_runtime_eval: false,
        }],
        triples: Vec::new(),
    };
    let manifest = CompiledBookManifest {
        book_name: "资源护栏测试书".to_string(),
        book_revision: 1,
        book_role: "character_and_lore_worldbook".to_string(),
        domain_summary: "P1-03 静态原文跳过与动态 EJS 原子回滚测试".to_string(),
        skill_slots: Vec::new(),
        entity_count: 1,
        compiled_entry_count: 1,
        updated_at_ms: 1_700_000_000_000,
    };
    ir_repo
        .upsert_compiled_book_bundles(vec![static_bundle], Some(manifest))
        .await
        .expect("seed static bundle succeeds");
    wi_repo.reset_counts();

    let service = WorldCompilerService::new(wi_repo.clone(), ir_repo.clone());
    let static_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "资源护栏测试书".to_string())],
                user_input: "请告诉我星塔巨卷的详细编号。".to_string(),
                explicit_token_budget: Some(100),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("oversized static verbatim skip plan succeeds");

    assert!(
        static_res.trace.verbatim_spans_fetched.is_empty(),
        "static unit with token_count > budget (100) must skip verbatim fetch: {:?}",
        static_res.trace.verbatim_spans_fetched
    );
    assert_eq!(
        wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst),
        0,
        "skipping oversized static verbatim must avoid storage get_entries_by_keys IO completely"
    );
    assert!(
        static_res.brief.text.contains("STATIC_COMPACT_LOD1_OK"),
        "unit must cleanly render via existing LoD-1 compact_text: {}",
        static_res.brief.text
    );
    assert!(
        !static_res.brief.text.contains("STATIC_RAW_TAIL_OVER_100"),
        "raw oversized text must not enter brief: {}",
        static_res.brief.text
    );
    assert!(static_res.brief.estimated_tokens <= 100);

    // Part B: Dynamic EJS output exceeding the entire turn `budget = 100` must be rejected
    // atomically with transaction rollback (never truncated mid-body, never copied into
    // `finalize_unit_text`, zero residual side effects), while short static survivor remains.
    let dyn_wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let dyn_ir_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let short_survivor = make_entry(
        "动态护栏书",
        1,
        "霜港哨站",
        &["霜港哨站"],
        "霜港哨站位于北岬「STATIC_SURVIVOR_100」。",
        false,
    );
    let oversized_dyn = make_entry(
        "动态护栏书",
        2,
        "霜港动态卷宗",
        &["霜港哨站"],
        "<% setvar('oversized_dyn_side_effect', 1); %>动态卷宗模板",
        false,
    );
    let valid_dyn = make_entry(
        "动态护栏书",
        3,
        "霜港潮汐仪",
        &["霜港潮汐仪"],
        "<% setvar('valid_dyn_side_effect', 1); %>潮汐模板",
        false,
    );
    dyn_wi_repo
        .put_book(
            "动态护栏书",
            1,
            vec![short_survivor, oversized_dyn, valid_dyn],
        )
        .await;

    let dyn_service = WorldCompilerService::new(dyn_wi_repo, dyn_ir_repo);
    dyn_service
        .compile_books(
            &["动态护栏书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile dynamic guard book succeeds");

    let over_budget_dyn_output = format!(
        "DYN_OVER_BUDGET_HEAD_{}DYN_OVER_BUDGET_TAIL",
        "这段动态模板输出故意远超百字总预算用于验证整条拒绝与事务回滚。".repeat(12)
    );
    assert!(estimate_tokens_fast(&over_budget_dyn_output) > 100);

    let budget_eval = TransactionalMockEvaluator::new(
        HashMap::from([(
            ("动态护栏书".to_string(), 2),
            (
                "oversized_dyn_side_effect".to_string(),
                over_budget_dyn_output.clone(),
            ),
        )]),
        |t, _| t.to_string(),
        None,
    );

    let over_budget_res = dyn_service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "动态护栏书".to_string())],
                user_input: "查看霜港哨站的当前情况。".to_string(),
                explicit_token_budget: Some(100),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
            Some(&budget_eval),
        )
        .await
        .expect("oversized dynamic budget rollback plan succeeds");

    assert!(
        over_budget_res.brief.text.contains("STATIC_SURVIVOR_100"),
        "short static survivor must remain admitted: {}",
        over_budget_res.brief.text
    );
    assert!(
        !over_budget_res.brief.text.contains("DYN_OVER_BUDGET_HEAD_")
            && !over_budget_res.brief.text.contains("DYN_OVER_BUDGET_TAIL"),
        "oversized dynamic EJS must NEVER be half-truncated into brief: {}",
        over_budget_res.brief.text
    );
    assert!(
        budget_eval.recorded_side_effects().is_empty(),
        "oversized dynamic EJS side effects must be 100% rolled back, got {:?}",
        budget_eval.recorded_side_effects()
    );
    assert!(budget_eval.rollback_calls.load(Ordering::SeqCst) >= 1);
    assert!(
        !budget_eval
            .recorded_finalize_invocations()
            .iter()
            .any(|(text, _)| text.contains("DYN_OVER_BUDGET_HEAD_")),
        "oversized dynamic EJS output must NEVER be copied into finalize_unit_text"
    );
    assert!(
        over_budget_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("dynamic_ejs_exceeds_turn_budget_rejected")),
        "expected explicit oversized-budget diagnostic, got {:?}",
        over_budget_res.trace.diagnostics
    );

    // Part C: Runaway dynamic EJS output exceeding `MAX_DYNAMIC_EJS_RUNTIME_BYTES` (512 KiB)
    // even under a huge 200,000-token budget must be rejected atomically & rolled back while
    // keeping a sibling valid dynamic EJS entry and its side effect intact.
    let runaway_output = format!("RUNAWAY_512K_HEAD_{}", "a".repeat(520 * 1024));
    let runaway_eval = TransactionalMockEvaluator::new(
        HashMap::from([
            (
                ("动态护栏书".to_string(), 2),
                ("runaway_512k_side_effect".to_string(), runaway_output),
            ),
            (
                ("动态护栏书".to_string(), 3),
                (
                    "valid_dyn_side_effect".to_string(),
                    "霜港潮汐仪读数正常「VALID_DYN_SURVIVOR_OK」。".to_string(),
                ),
            ),
        ]),
        |t, _| t.to_string(),
        None,
    );

    let runaway_res = dyn_service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "动态护栏书".to_string())],
                user_input: "检查霜港哨站和霜港潮汐仪的实时状态。".to_string(),
                explicit_token_budget: Some(200_000),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
            Some(&runaway_eval),
        )
        .await
        .expect("runaway 512 KiB dynamic EJS guard plan succeeds");

    assert!(
        runaway_res.brief.text.contains("VALID_DYN_SURVIVOR_OK"),
        "valid sibling dynamic EJS must survive after runaway rollback: {}",
        runaway_res.brief.text
    );
    assert!(
        !runaway_res.brief.text.contains("RUNAWAY_512K_HEAD_"),
        "runaway >512 KiB dynamic EJS must be rejected atomically without truncation"
    );
    assert_eq!(
        runaway_eval.recorded_side_effects(),
        vec!["valid_dyn_side_effect".to_string()],
        "ONLY valid dynamic sibling side effect may remain; runaway side effect must roll back"
    );
    assert!(
        !runaway_eval
            .recorded_finalize_invocations()
            .iter()
            .any(|(text, _)| text.contains("RUNAWAY_512K_HEAD_")),
        "runaway >512 KiB dynamic output must NEVER enter finalize_unit_text"
    );
    assert!(
        runaway_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("dynamic_ejs_oversized_bytes_rejected")),
        "expected explicit 512 KiB byte-guard diagnostic, got {:?}",
        runaway_res.trace.diagnostics
    );

    // Part D: `pre_evaluated_entries` exceeding `budget = 100` is likewise rejected atomically.
    let pre_eval_res = dyn_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "动态护栏书".to_string())],
                user_input: "查看霜港哨站的当前情况。".to_string(),
                explicit_token_budget: Some(100),
                pre_evaluated_entries: HashMap::from([(
                    ("动态护栏书".to_string(), 2),
                    over_budget_dyn_output,
                )]),
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("pre-evaluated oversized dynamic entry rejection succeeds");

    assert!(pre_eval_res.brief.text.contains("STATIC_SURVIVOR_100"));
    assert!(!pre_eval_res.brief.text.contains("DYN_OVER_BUDGET_HEAD_"));
    assert!(
        pre_eval_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("dynamic_ejs_exceeds_turn_budget_rejected")),
        "expected explicit diagnostic for oversized pre_evaluated_entries, got {:?}",
        pre_eval_res.trace.diagnostics
    );
}

#[tokio::test]
async fn v6_r2_p1_04_cjk_contract_ref_longest_match_never_activates_prefix_sibling_and_respects_gates()
 {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Character book with turn_contract citing:
    //  1) `[角色]:青岚雪` (exact target; prefix sibling `[角色]:青岚` must NEVER activate!)
    //  2) `[角色]:白鹭` (ambiguous same-name target across two entries -> must NOT force-promote!)
    //  3) `[描写]:房间光线` (unfocused Global sensory skill -> must NOT bypass sensory gate!)
    //  4) `[规则]:房间` (Global non-contract gameplay_mechanics -> must NOT bypass global gate!)
    let contract_entry = make_entry(
        "青岚角色书",
        1,
        "[强调] 回合锚定契约",
        &[],
        "【每回合强制输出契约】凡涉及以下条目请严格核对：[角色]:青岚雪、[角色]:白鹭、[描写]:房间光线、[规则]:房间「R2_CONTRACT_ACTIVE」。",
        true,
    );
    let qinglan_prefix = make_entry(
        "青岚角色书",
        2,
        "[角色]:青岚",
        &["旧剑阁独有密匙"],
        "角色档案：旧剑阁大长老，隐居孤峰多年「PREFIX_SIBLING_QINGLAN_LEAK」。",
        false,
    );
    let qinglanxue_target = make_entry(
        "青岚角色书",
        3,
        "[角色]:青岚雪",
        &["冰霜剑宗独有密匙"],
        "角色档案：冰霜剑宗少主，佩剑名唤霜华「EXACT_TARGET_QINGLANXUE_OK」。",
        false,
    );
    let bailu_a = make_entry(
        "青岚角色书",
        10,
        "[角色]:白鹭",
        &["东海商船密匙甲"],
        "角色档案：东海商船大副「AMBIGUOUS_BAILU_A_LEAK」。",
        false,
    );
    wi_repo
        .put_book(
            "青岚角色书",
            1,
            vec![contract_entry, qinglan_prefix, qinglanxue_target, bailu_a],
        )
        .await;

    let bailu_b = make_entry(
        "异域同名词典",
        11,
        "[角色]:白鹭",
        &["南境驿站密匙乙"],
        "角色档案：南境驿站信使「AMBIGUOUS_BAILU_B_LEAK」。",
        false,
    );
    wi_repo.put_book("异域同名词典", 1, vec![bailu_b]).await;

    // Unfocused Global sensory craft book.
    let sensory_charter = make_entry(
        "雾织五感描写引擎",
        1,
        "雾织五感描写引擎 · 核心总纲",
        &[],
        "【五感描写引擎·核心总纲】以微距光影、织物触感与呼吸湿度渲染氛围「SENSORY_CHARTER_BYPASS_LEAK」。",
        true,
    );
    let sensory_module = make_entry(
        "雾织五感描写引擎",
        2,
        "[描写]:房间光线",
        &["霜雾折射独有密匙"],
        "【五感描写引擎·光影】放大微尘浮光与冰冷折射层次「SENSORY_MODULE_BYPASS_LEAK」。",
        false,
    );
    wi_repo
        .put_book("雾织五感描写引擎", 1, vec![sensory_charter, sensory_module])
        .await;

    // Unrelated Global non-contract gameplay_mechanics book: target `房间` is an everyday mundane
    // term so `source_contract_referenced == true` while `passes_global_non_contract_skill_gate`
    // remains `false` (proving contract references CANNOT bypass the Global skill gate).
    let global_mech = make_entry(
        "异界全局玩法规则书",
        1,
        "[规则]:房间",
        &["异界星阵独有密匙"],
        "【玩法机制】进行异界星阵检定时投掷2d10并扣除灵契值「GLOBAL_MECH_BYPASS_LEAK」。",
        true,
    );
    wi_repo
        .put_book("异界全局玩法规则书", 1, vec![global_mech])
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let scoped_books = vec![
        (WorldBookScope::Character, "青岚角色书".to_string()),
        (WorldBookScope::Global, "异域同名词典".to_string()),
        (WorldBookScope::Global, "雾织五感描写引擎".to_string()),
        (WorldBookScope::Global, "异界全局玩法规则书".to_string()),
    ];

    // User mentions ONLY `青岚雪`, plus everyday targets `房间光线` and `房间`; recent history
    // mentions ambiguous `白鹭` (in `recent_scan_lower`, so unique contract targets would hydrate
    // while ambiguous duplicate `[角色]:白鹭` must NOT force-upgrade).
    let chat_history = vec![(
        "user".to_string(),
        "刚才在集市门口听路人随口提了一句白鹭。".to_string(),
    )];
    let user_input =
        "我在廊桥遇见了青岚雪，她指了指窗边的房间光线，顺便提醒我整理房间。".to_string();

    // Verify deterministic local planner path.
    let local_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: scoped_books.clone(),
                chat_history: chat_history.clone(),
                user_input: user_input.clone(),
                token_budget: 6_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("contract ref longest-match + gate plan succeeds");

    assert!(
        local_res.brief.text.contains("R2_CONTRACT_ACTIVE"),
        "pinned turn_contract must be active: {}",
        local_res.brief.text
    );
    assert!(
        local_res.brief.text.contains("EXACT_TARGET_QINGLANXUE_OK")
            && local_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("青岚角色书#3#")),
        "exact target `[角色]:青岚雪` must be admitted via contract ref: ids={:?}\n{}",
        local_res.brief.included_unit_ids,
        local_res.brief.text
    );
    assert!(
        !local_res.brief.text.contains("PREFIX_SIBLING_QINGLAN_LEAK")
            && !local_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("青岚角色书#2#")),
        "CJK prefix sibling `[角色]:青岚` must NEVER activate when only `青岚雪` is mentioned: ids={:?}, ppr={:?}, diags={:?}, brief={}",
        local_res.brief.included_unit_ids,
        local_res.trace.ppr_promoted_units,
        local_res.trace.diagnostics,
        local_res.brief.text
    );
    assert!(
        !local_res.brief.text.contains("AMBIGUOUS_BAILU_A_LEAK")
            && !local_res.brief.text.contains("AMBIGUOUS_BAILU_B_LEAK"),
        "ambiguous same-name `[角色]:白鹭` must NEVER force-promote either duplicate entry: {}",
        local_res.brief.text
    );
    assert!(
        !local_res.brief.text.contains("SENSORY_CHARTER_BYPASS_LEAK")
            && !local_res.brief.text.contains("SENSORY_MODULE_BYPASS_LEAK")
            && !local_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("雾织五感描写引擎#")),
        "contract ref must NEVER bypass sensory focus gate: ids={:?}\n{}",
        local_res.brief.included_unit_ids,
        local_res.brief.text
    );
    assert!(
        !local_res.brief.text.contains("GLOBAL_MECH_BYPASS_LEAK")
            && !local_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("异界全局玩法规则书#")),
        "contract ref must NEVER bypass Global non-contract skill gate: ids={:?}\n{}",
        local_res.brief.included_unit_ids,
        local_res.brief.text
    );

    // Also verify LLM Reconstructor path: even if LLM forgets `青岚雪` or tries to select gated
    // entries, `青岚雪` is promoted while prefix sibling & gated sensory/global skills stay blocked.
    let llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [
                    "雾织五感描写引擎#2#u00:sensory_rule",
                    "异界全局玩法规则书#1#u00:mechanics"
                ],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 200,
            completion_tokens: 40,
        })
    });
    let llm_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books,
                chat_history,
                user_input,
                token_budget: 6_000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&llm),
        )
        .await
        .expect("LLM path contract ref + gate plan succeeds");

    assert!(llm_res.brief.text.contains("EXACT_TARGET_QINGLANXUE_OK"));
    assert!(!llm_res.brief.text.contains("PREFIX_SIBLING_QINGLAN_LEAK"));
    assert!(!llm_res.brief.text.contains("AMBIGUOUS_BAILU_A_LEAK"));
    assert!(!llm_res.brief.text.contains("AMBIGUOUS_BAILU_B_LEAK"));
    assert!(!llm_res.brief.text.contains("SENSORY_MODULE_BYPASS_LEAK"));
    assert!(!llm_res.brief.text.contains("GLOBAL_MECH_BYPASS_LEAK"));
}

/// In-memory repository + service-layer PPR contract test verifying that book-level
/// `sensory_craft_pack` propagation rewrites persisted triple `unit_id`s in lockstep with
/// compiled `:sensory_rule` units and that persisted triples bridge PPR recall cleanly.
#[tokio::test]
async fn v6_r2_p1_01_book_propagation_persisted_triples_remain_valid_for_ppr_retrieval() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let book_name = "幽廊感官手札".to_string();

    // 3 clear sensory entries trigger book-level `sensory_craft_pack` propagation onto ambiguous
    // non-profile entry #4 (which also emits structured triples), while explicit character profile
    // #5 (`[角色]:林雾`) stays protected as `DeclarativeEntity`.
    let entries = vec![
        make_entry(
            &book_name,
            1,
            "光影与视觉特写模板",
            &["逆光轮廓", "霜纹冷光"],
            "重点刻画逆光轮廓、霜纹冷光层次与空气尘埃漂浮的视觉质感「SENSORY_BASE_01」。",
            false,
        ),
        make_entry(
            &book_name,
            2,
            "空气气味与嗅觉描写",
            &["潮湿石壁", "松脂余烟"],
            "通过潮湿石壁、旧纸张与松脂余烟的嗅觉层次渲染场景氛围「SENSORY_BASE_02」。",
            false,
        ),
        make_entry(
            &book_name,
            3,
            "温度与触觉细节描写",
            &["指尖微凉", "粗呢织物"],
            "聚焦指尖微凉、粗呢织物纹理与呼吸温差等细微触觉变化「SENSORY_BASE_03」。",
            false,
        ),
        make_entry(
            &book_name,
            4,
            "雨夜长廊慢镜头素材",
            &["雨夜长廊", "霜灯钟楼"],
            "阵营：雾影剧团\n关联：霜灯钟楼\n宿敌：白银巡夜人\n水滴顺着廊檐滑落，脚步在湿润石板上激起轻响，雾气缓缓漫过石阶「PROPAGATED_SENSORY_TRIPLE_OK」。",
            false,
        ),
        make_entry(
            &book_name,
            5,
            "[角色]:林雾",
            &["林雾"],
            "外貌：黑发灰瞳，常穿深蓝风衣。\n阵营：雾影剧团\n关联：霜灯钟楼\n性格：沉静内敛，守望旧港钟楼「CHAR_PROFILE_PROTECTED_OK」。",
            false,
        ),
    ];

    wi_repo.put_book(&book_name, 1, entries).await;
    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());

    service
        .compile_books(
            std::slice::from_ref(&book_name),
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile sensory book with propagation succeeds");

    // Read back persisted IR directly from repository storage.
    let manifests = compiler_repo
        .list_book_manifests(std::slice::from_ref(&book_name))
        .await
        .expect("read manifests succeeds");
    assert_eq!(manifests.len(), 1);
    assert_eq!(
        manifests[0].book_role, "sensory_craft_pack",
        "book must classify as sensory_craft_pack"
    );

    let persisted_units = compiler_repo
        .list_compiled_units(std::slice::from_ref(&book_name))
        .await
        .expect("read persisted units succeeds");
    let persisted_triples = compiler_repo
        .list_compiled_triples(std::slice::from_ref(&book_name))
        .await
        .expect("read persisted triples succeeds");

    let valid_unit_ids: HashSet<&str> =
        persisted_units.iter().map(|u| u.unit_id.as_str()).collect();

    let propagated_units: Vec<&CompiledUnit> =
        persisted_units.iter().filter(|u| u.uid == 4).collect();
    assert!(
        !propagated_units.is_empty(),
        "propagated entry #4 must persist compiled units"
    );
    for unit in &propagated_units {
        assert_eq!(unit.facet, "sensory_rule");
        assert_eq!(unit.domain_slot, "sensory_craft");
        assert!(
            unit.unit_id.ends_with(":sensory_rule"),
            "propagated unit_id must end with :sensory_rule, got {}",
            unit.unit_id
        );
    }
    let propagated_unit_ids: HashSet<&str> = propagated_units
        .iter()
        .map(|u| u.unit_id.as_str())
        .collect();

    let propagated_triples: Vec<&CompiledTriple> =
        persisted_triples.iter().filter(|t| t.uid == 4).collect();
    assert!(
        !propagated_triples.is_empty(),
        "propagated entry #4 must persist non-empty triples for PPR retrieval"
    );
    for triple in &propagated_triples {
        assert!(
            propagated_unit_ids.contains(triple.unit_id.as_str()),
            "every persisted triple of propagated entry #4 must match its new :sensory_rule unit_id; found dangling `{}` vs valid {:?}",
            triple.unit_id,
            propagated_unit_ids
        );
    }

    // 100% referential integrity across ALL persisted triples in the book.
    for triple in &persisted_triples {
        assert!(
            valid_unit_ids.contains(triple.unit_id.as_str()),
            "persisted triple unit_id `{}` must exist in persisted units {:?}",
            triple.unit_id,
            valid_unit_ids
        );
    }

    // Explicit character profile #5 remains DeclarativeEntity.
    let char_entries = compiler_repo
        .list_compiled_entries(std::slice::from_ref(&book_name))
        .await
        .expect("read persisted entries succeeds");
    let entry5 = char_entries
        .iter()
        .find(|e| e.uid == 5)
        .expect("entry #5 persisted");
    assert_eq!(entry5.role_kind, EntrySemanticRole::DeclarativeEntity);

    let char_unit_ids: HashSet<&str> = persisted_units
        .iter()
        .filter(|u| u.uid == 5)
        .map(|u| u.unit_id.as_str())
        .collect();

    // In-memory repository + service-layer PPR recall checks:
    // 1) Query intentionally omits entry #4's title and keys (`雨夜长廊` / `霜灯钟楼`), anchoring
    //    only entry #1 (`逆光轮廓` -> sensory focus) and entry #5 (`林雾` -> shared persisted
    //    triples `雾影剧团` / `霜灯钟楼`) so entry #4 must be promoted by PPR via its rewritten
    //    `:sensory_rule` persisted triples.
    let res_into_propagated = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, book_name.clone())],
                user_input: "林雾在逆光轮廓下静立，请细致刻画她的身影。".to_string(),
                token_budget: 6_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("service-layer PPR retrieval into propagated entry succeeds");

    assert!(
        res_into_propagated
            .trace
            .ppr_promoted_units
            .iter()
            .any(|id| propagated_unit_ids.contains(id.as_str())),
        "propagated sensory entry #4 must be promoted by PPR via persisted triples; promoted={:?}, expected one of {:?}",
        res_into_propagated.trace.ppr_promoted_units,
        propagated_unit_ids
    );
    assert!(
        res_into_propagated
            .brief
            .text
            .contains("CHAR_PROFILE_PROTECTED_OK"),
        "protected character profile #5 must be recalled cleanly: {}",
        res_into_propagated.brief.text
    );

    // 2) Reverse PPR bridge check: query seeds ONLY propagated sensory entry #4 (`雨夜长廊`) and
    //    omits entry #5's title/key (`林雾`) and shared entity labels (`雾影剧团` / `霜灯钟楼`).
    //    Entry #5 (`DeclarativeEntity`) is promoted in `trace.ppr_promoted_units` ONLY because
    //    entry #4's persisted triples carry the rewritten `:sensory_rule` `unit_id` (stale `:core`
    //    triples would be dropped by `surviving_unit_ids` filtering and break the bridge).
    let res_from_propagated = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, book_name)],
                user_input: "请细描雨夜长廊的氛围。".to_string(),
                token_budget: 6_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("service-layer PPR bridge from propagated entry succeeds");

    assert!(
        res_from_propagated
            .trace
            .ppr_promoted_units
            .iter()
            .any(|id| char_unit_ids.contains(id.as_str())),
        "persisted `:sensory_rule` triples of entry #4 must bridge PPR to character profile #5; promoted={:?}, expected one of {:?}",
        res_from_propagated.trace.ppr_promoted_units,
        char_unit_ids
    );
    assert!(
        res_from_propagated
            .brief
            .text
            .contains("PROPAGATED_SENSORY_TRIPLE_OK"),
        "propagated sensory entry #4 must be recalled cleanly via persisted IR: {}",
        res_from_propagated.brief.text
    );
}

#[tokio::test]
async fn v6_r3_p2_03_cjk_connector_char_longer_sibling_masks_shorter_contract_ref_in_dialogue() {
    let build_service = |contract_text: &str| {
        let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
        let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
        let contract_entry = make_entry(
            "青山人物志",
            1,
            "[强调] 角色出场核对契约",
            &[],
            contract_text,
            true,
        );
        let qingshan_short = make_entry(
            "青山人物志",
            2,
            "[角色]:青山",
            &["东岸老渡口独有密匙"],
            "角色档案：东岸老渡口船夫，守望渔火多年「TARGET_QINGSHAN_SHORT」。",
            false,
        );
        let qingshan_kazuya_long = make_entry(
            "青山人物志",
            3,
            "[角色]:青山和也",
            &["西京商馆少东家独有密匙"],
            "角色档案：西京商馆少东家，精于远航账目与商会谈判「TARGET_QINGSHAN_KAZUYA_LONG」。",
            false,
        );
        let entries = vec![contract_entry, qingshan_short, qingshan_kazuya_long];
        (wi_repo, compiler_repo, entries)
    };
    let empty_llm = || {
        MockCompilerLlm::new(|_| {
            Ok(CompilerLlmResponse {
                text: json!({
                    "rejected_false_positives": [],
                    "selected_world_facts": [],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [],
                    "synthesized_craft_and_rules": null
                })
                .to_string(),
                prompt_tokens: 120,
                completion_tokens: 30,
            })
        })
    };

    // Scenario A: contract cites ONLY `[角色]:青山`; user dialogue mentions ONLY `"今天青山和也来访了"`.
    // Even though `'和'` is a CJK connector char in `CJK_CONTRACT_REF_RIGHT_BOUNDARY_CHARS`,
    // real longer sibling `[角色]:青山和也` must mask `"青山"` in dialogue so `[角色]:青山` NEVER
    // activates on either the local planner path or the LLM Reconstructor contract-ref path.
    {
        let (wi_repo, compiler_repo, entries) = build_service(
            "【每回合强制输出契约】请遵循[角色]:青山的设定「CONTRACT_SHORT_ACTIVE」。",
        );
        wi_repo.put_book("青山人物志", 1, entries).await;
        let service = WorldCompilerService::new(wi_repo, compiler_repo);

        let local_res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, "青山人物志".to_string())],
                    user_input: "今天青山和也来访了".to_string(),
                    token_budget: 6_000,
                    use_llm_reconstructor: false,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("scenario A local plan succeeds");

        assert!(local_res.brief.text.contains("CONTRACT_SHORT_ACTIVE"));
        assert!(
            !local_res.brief.text.contains("TARGET_QINGSHAN_SHORT")
                && !local_res
                    .brief
                    .included_unit_ids
                    .iter()
                    .any(|id| id.starts_with("青山人物志#2#")),
            "shorter `[角色]:青山` must NEVER activate on local path when dialogue only mentions real longer sibling `青山和也`: ids={:?}\n{}",
            local_res.brief.included_unit_ids,
            local_res.brief.text
        );

        let llm = empty_llm();
        let llm_res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, "青山人物志".to_string())],
                    user_input: "今天青山和也来访了".to_string(),
                    token_budget: 6_000,
                    use_llm_reconstructor: true,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                Some(&llm),
            )
            .await
            .expect("scenario A LLM plan succeeds");

        assert!(llm_res.brief.text.contains("CONTRACT_SHORT_ACTIVE"));
        assert!(
            !llm_res.brief.text.contains("TARGET_QINGSHAN_SHORT")
                && !llm_res
                    .brief
                    .included_unit_ids
                    .iter()
                    .any(|id| id.starts_with("青山人物志#2#")),
            "shorter `[角色]:青山` must NEVER receive contract-ref promotion when dialogue only mentions `青山和也`: ids={:?}\n{}",
            llm_res.brief.included_unit_ids,
            llm_res.brief.text
        );
    }

    // Scenario B: contract cites `[角色]:青山和也的设定` (and `[角色]:青山和也中的信息` /
    // `[角色]:青山和也档案`); dialogue mentions `"今天青山和也来访了"` -> ONLY `青山和也` activates
    // on both local and LLM contract-ref paths, NEVER `青山`.
    for contract_text in [
        "【每回合强制输出契约】请遵循[角色]:青山和也的设定「CONTRACT_LONG_ACTIVE」。",
        "【每回合强制输出契约】请遵循[角色]:青山和也中的信息，并核对[角色]:青山和也档案「CONTRACT_LONG_ACTIVE」。",
    ] {
        let (wi_repo, compiler_repo, entries) = build_service(contract_text);
        wi_repo.put_book("青山人物志", 1, entries).await;
        let service = WorldCompilerService::new(wi_repo, compiler_repo);

        for use_llm in [false, true] {
            let llm = empty_llm();
            let res = service
                .plan_world_context(
                    &PlannedWorldContextRequest {
                        scoped_books: vec![(WorldBookScope::Character, "青山人物志".to_string())],
                        user_input: "今天青山和也来访了".to_string(),
                        token_budget: 6_000,
                        use_llm_reconstructor: use_llm,
                        enable_atomic_closure: true,
                        ..Default::default()
                    },
                    use_llm.then_some(&llm as &dyn WorldCompilerLlmClient),
                )
                .await
                .expect("scenario B plan succeeds");

            assert!(res.brief.text.contains("CONTRACT_LONG_ACTIVE"));
            assert!(
                res.brief.text.contains("TARGET_QINGSHAN_KAZUYA_LONG")
                    && res
                        .brief
                        .included_unit_ids
                        .iter()
                        .any(|id| id.starts_with("青山人物志#3#")),
                "longer `[角色]:青山和也` must activate (use_llm={use_llm}) for `{contract_text}`: ids={:?}\n{}",
                res.brief.included_unit_ids,
                res.brief.text
            );
            assert!(
                !res.brief.text.contains("TARGET_QINGSHAN_SHORT")
                    && !res
                        .brief
                        .included_unit_ids
                        .iter()
                        .any(|id| id.starts_with("青山人物志#2#")),
                "shorter `[角色]:青山` must NEVER activate (use_llm={use_llm}) for `{contract_text}`: ids={:?}\n{}",
                res.brief.included_unit_ids,
                res.brief.text
            );
        }
    }

    // Scenario B2: contract has ONLY a non-boundary-suffixed longer target `[角色]:青山和也档案` ->
    // contract scanner must NEVER fall back to `[角色]:青山` by truncating at connector char `'和'`.
    {
        let (wi_repo, compiler_repo, entries) = build_service(
            "【每回合强制输出契约】请查阅[角色]:青山和也档案「CONTRACT_NON_BOUNDARY_ACTIVE」。",
        );
        wi_repo.put_book("青山人物志", 1, entries).await;
        let service = WorldCompilerService::new(wi_repo, compiler_repo);

        let llm = empty_llm();
        let llm_res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, "青山人物志".to_string())],
                    user_input: "青山去了港口".to_string(),
                    token_budget: 6_000,
                    use_llm_reconstructor: true,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                Some(&llm),
            )
            .await
            .expect("scenario B2 LLM plan succeeds");

        assert!(llm_res.brief.text.contains("CONTRACT_NON_BOUNDARY_ACTIVE"));
        assert!(
            !llm_res.brief.text.contains("TARGET_QINGSHAN_SHORT")
                && !llm_res
                    .brief
                    .included_unit_ids
                    .iter()
                    .any(|id| id.starts_with("青山人物志#2#")),
            "contract `[角色]:青山和也档案` must NEVER fall back to shorter `[角色]:青山`: ids={:?}\n{}",
            llm_res.brief.included_unit_ids,
            llm_res.brief.text
        );
    }

    // Scenario C: contract cites `请遵循[角色]:青山的设定`; user dialogue independently mentions
    // `"青山去了港口"` -> `[角色]:青山` activates normally on both local & LLM contract-ref paths
    // while `[角色]:青山和也` stays inactive. Also verify `"青山和也与青山同行去了港口"` still
    // activates `[角色]:青山` via its independent mention outside `"青山和也"`.
    {
        let (wi_repo, compiler_repo, entries) =
            build_service("【每回合强制输出契约】请遵循[角色]:青山的设定「CONTRACT_SHORT_OK」。");
        wi_repo.put_book("青山人物志", 1, entries).await;
        let service = WorldCompilerService::new(wi_repo, compiler_repo);

        for use_llm in [false, true] {
            let llm = empty_llm();
            let res = service
                .plan_world_context(
                    &PlannedWorldContextRequest {
                        scoped_books: vec![(WorldBookScope::Character, "青山人物志".to_string())],
                        user_input: "青山去了港口".to_string(),
                        token_budget: 6_000,
                        use_llm_reconstructor: use_llm,
                        enable_atomic_closure: true,
                        ..Default::default()
                    },
                    use_llm.then_some(&llm as &dyn WorldCompilerLlmClient),
                )
                .await
                .expect("scenario C plan succeeds");

            assert!(res.brief.text.contains("CONTRACT_SHORT_OK"));
            assert!(
                res.brief.text.contains("TARGET_QINGSHAN_SHORT")
                    && res
                        .brief
                        .included_unit_ids
                        .iter()
                        .any(|id| id.starts_with("青山人物志#2#")),
                "independent mention `青山去了港口` must activate `[角色]:青山` (use_llm={use_llm}): ids={:?}\n{}",
                res.brief.included_unit_ids,
                res.brief.text
            );
            if use_llm {
                assert!(
                    !res.brief.text.contains("TARGET_QINGSHAN_KAZUYA_LONG")
                        && !res
                            .brief
                            .included_unit_ids
                            .iter()
                            .any(|id| id.starts_with("青山人物志#3#")),
                    "uncited longer sibling `[角色]:青山和也` must NOT receive contract-ref promotion for `青山去了港口`: ids={:?}\n{}",
                    res.brief.included_unit_ids,
                    res.brief.text
                );
            }
        }

        let llm = empty_llm();
        let co_mention_res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, "青山人物志".to_string())],
                    user_input: "青山和也与青山同行去了港口".to_string(),
                    token_budget: 6_000,
                    use_llm_reconstructor: true,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                Some(&llm),
            )
            .await
            .expect("scenario C independent co-mention plan succeeds");

        assert!(
            co_mention_res.brief.text.contains("TARGET_QINGSHAN_SHORT")
                && co_mention_res
                    .brief
                    .included_unit_ids
                    .iter()
                    .any(|id| id.starts_with("青山人物志#2#")),
            "independent mention of `青山` alongside `青山和也` must still activate `[角色]:青山`: ids={:?}\n{}",
            co_mention_res.brief.included_unit_ids,
            co_mention_res.brief.text
        );
        assert!(
            !co_mention_res
                .brief
                .text
                .contains("TARGET_QINGSHAN_KAZUYA_LONG")
                && !co_mention_res
                    .brief
                    .included_unit_ids
                    .iter()
                    .any(|id| id.starts_with("青山人物志#3#")),
            "uncited `[角色]:青山和也` must NOT receive contract-ref promotion on LLM path: ids={:?}\n{}",
            co_mention_res.brief.included_unit_ids,
            co_mention_res.brief.text
        );
    }
}

#[tokio::test]
async fn v7_functional_blue_light_rule_survives_across_title_and_scope_matrix() {
    const RULE_BODY: &str = "每次回复必须以【旅行日志】开头，并使用第二人称。";

    let extract_mandatory_section = |brief_text: &str| -> String {
        let start = brief_text
            .find("<mandatory_constraints>")
            .unwrap_or_else(|| panic!("expected <mandatory_constraints> in brief:\n{brief_text}"));
        let end = brief_text[start..]
            .find("</mandatory_constraints>")
            .map(|rel| start + rel)
            .unwrap_or_else(|| panic!("expected </mandatory_constraints> in brief:\n{brief_text}"));
        brief_text[start..end].to_string()
    };

    let matrix = [
        ("旁白规则", WorldBookScope::Character),
        ("[强调]:旁白规则", WorldBookScope::Character),
        ("旁白规则", WorldBookScope::Global),
        ("[强调]:旁白规则", WorldBookScope::Global),
    ];

    for (title, scope) in matrix {
        let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
        let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

        let rule_entry = make_entry("旅行世界书", 1, title, &[], RULE_BODY, true);
        let filler = make_entry(
            "旅行世界书",
            2,
            "旧港口营地",
            &["旧港口营地"],
            "旧港口营地背靠防波堤，夜晚海风清凉。",
            false,
        );
        wi_repo
            .put_book("旅行世界书", 1, vec![rule_entry, filler])
            .await;

        let service = WorldCompilerService::new(wi_repo, compiler_repo);

        // 1. Local planner path on an unrelated daily turn.
        let local_res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(scope, "旅行世界书".to_string())],
                    user_input: "今天我们在营地生火煮茶，聊聊明天的行程安排。".to_string(),
                    token_budget: 4_000,
                    use_llm_reconstructor: false,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("local plan succeeds");

        assert!(
            local_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("旅行世界书#1#")),
            "local path ({title}, {scope:?}) must pin blue-light rule: {:?}",
            local_res.brief.included_unit_ids
        );
        let local_mandatory = extract_mandatory_section(&local_res.brief.text);
        assert!(
            local_mandatory.contains(RULE_BODY),
            "local path ({title}, {scope:?}) must emit rule inside <mandatory_constraints>:\n{}",
            local_res.brief.text
        );

        // 2. LLM Reconstructor path (forgetful LLM drops all skills; Rust still pins deterministically).
        let forgetful_llm = MockCompilerLlm::new(|_| {
            Ok(CompilerLlmResponse {
                text: json!({
                    "rejected_false_positives": [],
                    "selected_world_facts": [],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [],
                    "synthesized_craft_and_rules": null
                })
                .to_string(),
                prompt_tokens: 160,
                completion_tokens: 36,
            })
        });

        let llm_res = service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(scope, "旅行世界书".to_string())],
                    user_input: "晚风拂过营地，大家安静地喝着热茶。".to_string(),
                    token_budget: 4_000,
                    use_llm_reconstructor: true,
                    enable_atomic_closure: true,
                    ..Default::default()
                },
                Some(&forgetful_llm),
            )
            .await
            .expect("llm plan succeeds");

        assert!(
            llm_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("旅行世界书#1#")),
            "LLM path ({title}, {scope:?}) must pin blue-light rule: {:?}",
            llm_res.brief.included_unit_ids
        );
        let llm_mandatory = extract_mandatory_section(&llm_res.brief.text);
        assert!(
            llm_mandatory.contains(RULE_BODY),
            "LLM path ({title}, {scope:?}) must emit rule inside <mandatory_constraints>:\n{}",
            llm_res.brief.text
        );
    }
}

#[tokio::test]
async fn v7_probability_zero_green_light_blocked_and_delayed_blue_light_preserved() {
    use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    let mut prob_zero_green = make_entry(
        "门控校验书",
        1,
        "星辉密卷",
        &["星辉密卷"],
        "星辉密卷记录着古代天文学家的隐藏观测坐标「PROB_ZERO_GREEN_MUST_BLOCK」。",
        false,
    );
    prob_zero_green.use_probability = true;
    prob_zero_green.probability = 0;

    let mut delayed_blue = make_entry(
        "门控校验书",
        2,
        "旁白规则",
        &[],
        "每次回复必须以【编年史】开头，并使用第二人称「DELAYED_BLUE_MUST_SURVIVE」。",
        true,
    );
    delayed_blue.delay = Some(10);

    let mut delayed_green = make_entry(
        "门控校验书",
        3,
        "幽暗地窖",
        &["幽暗地窖"],
        "幽暗地窖深处藏有一口青铜钟与刻纹密道「DELAYED_GREEN_MUST_BLOCK」。",
        false,
    );
    delayed_green.delay = Some(10);

    let mut control_green = make_entry(
        "门控校验书",
        4,
        "白银灯塔",
        &["白银灯塔"],
        "白银灯塔的雾钟每逢涨潮鸣响三次「CONTROL_GREEN_OK」。",
        false,
    );
    control_green.use_probability = true;
    control_green.probability = 100;

    wi_repo
        .put_book(
            "门控校验书",
            1,
            vec![prob_zero_green, delayed_blue, delayed_green, control_green],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo);
    let user_input = "第1轮开场：我查看白银灯塔旁的星辉密卷，并推开幽暗地窖的石门。".to_string();

    let build_turn_req = |total_chat_messages: usize, use_llm: bool| PlannedWorldContextRequest {
        scoped_books: vec![(WorldBookScope::Character, "门控校验书".to_string())],
        user_input: user_input.clone(),
        token_budget: 4_000,
        use_llm_reconstructor: use_llm,
        enable_atomic_closure: true,
        green_light_config: Some(GreenLightConfig::default()),
        scan_context: Some(GreenLightScanContext {
            total_chat_messages,
            messages: vec![user_input.clone()],
            ..Default::default()
        }),
        ..Default::default()
    };

    // 1. Turn 1 (`total_chat_messages = 1`) on local path:
    //    - `prob_zero_green` (#1) blocked despite exact key hit
    //    - `delayed_blue` (#2, constant + delay=10) preserved (Pass 0 alignment)
    //    - `delayed_green` (#3, non-constant + delay=10) blocked
    //    - `control_green` (#4, prob=100) admitted
    let local_turn1 = service
        .plan_world_context(&build_turn_req(1, false), None)
        .await
        .expect("turn 1 local plan succeeds");

    assert!(
        local_turn1
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("门控校验书#2#"))
            && local_turn1.brief.text.contains("DELAYED_BLUE_MUST_SURVIVE"),
        "constant blue-light entry with delay=10 must survive on turn 1 (local path): ids={:?}\n{}",
        local_turn1.brief.included_unit_ids,
        local_turn1.brief.text
    );
    assert!(
        local_turn1.brief.text.contains("CONTROL_GREEN_OK"),
        "control green-light entry with probability=100 must activate on turn 1: {}",
        local_turn1.brief.text
    );
    assert!(
        !local_turn1
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("门控校验书#1#"))
            && !local_turn1
                .brief
                .text
                .contains("PROB_ZERO_GREEN_MUST_BLOCK"),
        "green-light entry with use_probability=true, probability=0 must NEVER inject (local path): ids={:?}\n{}",
        local_turn1.brief.included_unit_ids,
        local_turn1.brief.text
    );
    assert!(
        !local_turn1
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("门控校验书#3#"))
            && !local_turn1.brief.text.contains("DELAYED_GREEN_MUST_BLOCK"),
        "green-light entry with delay=10 must be blocked on turn 1 (local path): ids={:?}\n{}",
        local_turn1.brief.included_unit_ids,
        local_turn1.brief.text
    );

    // 2. Turn 1 (`total_chat_messages = 1`) on LLM Reconstructor path:
    //    Verify ineligible #1 and #3 neither enter the slate nor get injected even if LLM
    //    attempts to select their unit IDs explicitly.
    let captured_slate = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured_clone = Arc::clone(&captured_slate);
    let eager_llm = MockCompilerLlm::new(move |req| {
        let ids = extract_slate_unit_ids(&req.user_prompt);
        *captured_clone.lock().unwrap() = ids;
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [
                    "门控校验书#1#u00:core",
                    "门控校验书#3#u00:core",
                    "门控校验书#4#u00:core"
                ],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 200,
            completion_tokens: 50,
        })
    });

    let llm_turn1 = service
        .plan_world_context(&build_turn_req(1, true), Some(&eager_llm))
        .await
        .expect("turn 1 llm plan succeeds");

    let slate_ids = captured_slate.lock().unwrap().clone();
    assert!(
        !slate_ids
            .iter()
            .any(|id| id.starts_with("门控校验书#1#") || id.starts_with("门控校验书#3#")),
        "ineligible prob=0 and delayed green-light entries must never enter LLM slate: {slate_ids:?}"
    );
    assert!(
        llm_turn1
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("门控校验书#2#"))
            && llm_turn1.brief.text.contains("DELAYED_BLUE_MUST_SURVIVE"),
        "constant blue-light entry with delay=10 must survive on turn 1 (LLM path): ids={:?}\n{}",
        llm_turn1.brief.included_unit_ids,
        llm_turn1.brief.text
    );
    assert!(
        llm_turn1.brief.text.contains("CONTROL_GREEN_OK"),
        "control green-light entry must survive on turn 1 (LLM path): {}",
        llm_turn1.brief.text
    );
    assert!(
        !llm_turn1
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("门控校验书#1#"))
            && !llm_turn1.brief.text.contains("PROB_ZERO_GREEN_MUST_BLOCK"),
        "green-light prob=0 must NEVER inject even when LLM hallucinates its unit_id: ids={:?}\n{}",
        llm_turn1.brief.included_unit_ids,
        llm_turn1.brief.text
    );
    assert!(
        !llm_turn1
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("门控校验书#3#"))
            && !llm_turn1.brief.text.contains("DELAYED_GREEN_MUST_BLOCK"),
        "green-light delay=10 must remain blocked on turn 1 (LLM path): ids={:?}\n{}",
        llm_turn1.brief.included_unit_ids,
        llm_turn1.brief.text
    );

    // 3. Turn 11 (`total_chat_messages = 11 > delay 10`) positive control:
    //    `delayed_green` (#3) now activates cleanly while `prob_zero_green` (#1) stays blocked.
    let local_turn11 = service
        .plan_world_context(&build_turn_req(11, false), None)
        .await
        .expect("turn 11 local plan succeeds");
    assert!(
        local_turn11.brief.text.contains("DELAYED_GREEN_MUST_BLOCK"),
        "delayed green-light entry (#3) must activate once turn exceeds delay=10: {}",
        local_turn11.brief.text
    );
    assert!(
        !local_turn11
            .brief
            .text
            .contains("PROB_ZERO_GREEN_MUST_BLOCK"),
        "probability=0 green-light entry (#1) must remain blocked on turn 11 too: {}",
        local_turn11.brief.text
    );
}

#[tokio::test]
async fn v7_explicit_policy_decorator_overrides_heuristic_classification() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // 1. Declarative blue-light entry with explicit `@@policy:mandatory` -> promoted to
    //    `turn_contract` and pinned in `<mandatory_constraints>` even on unrelated turns.
    let mut forced_mandatory = make_entry(
        "策略覆写测试书",
        1,
        "银门备忘",
        &[],
        "银门开启的唯一口令是紫藤花，门后通向旧图书馆北翼「POLICY_MANDATORY_OVERRIDE」。",
        true,
    );
    forced_mandatory.decorators = vec!["@@policy:mandatory".to_string()];

    // 2. Imperative `[强调]` blue-light entry with explicit `@@policy:background` -> demoted to
    //    ordinary DeclarativeEntity background lore (NEVER pinned on unrelated turns).
    let mut demoted_background = make_entry(
        "策略覆写测试书",
        2,
        "[强调]:旁白规则",
        &["旅行日志规范"],
        "每次回复必须以【旅行日志】开头，严禁替玩家决定台词「POLICY_BACKGROUND_DEMOTED」。",
        true,
    );
    demoted_background.decorators = vec!["@@policy:background".to_string()];

    // 3. Active scene entity + peripheral background entries to emulate a normal multi-entry book.
    let active_char = make_entry(
        "策略覆写测试书",
        3,
        "塞蕾娜",
        &["塞蕾娜"],
        "塞蕾娜是雾港灯塔守望者，擅长观测海峡潮汐与暗礁信号「ACTIVE_SCENE_CHAR」。",
        false,
    );
    let bg_fillers: Vec<WorldEntry> = (4..=6_i64)
        .map(|uid| {
            make_entry(
                "策略覆写测试书",
                uid,
                &format!("远洋港口纪事{uid}"),
                &[&format!("远洋纪事{uid}")],
                &format!("南极气象站第{uid}号年度水文观测日志摘要。"),
                true,
            )
        })
        .collect();

    let mut entries = vec![forced_mandatory, demoted_background, active_char];
    entries.extend(bg_fillers);
    wi_repo.put_book("策略覆写测试书", 1, entries).await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    let unrelated_turn = "今晚我们在灯塔旁向塞蕾娜打听海峡潮汐变化。".to_string();

    // Path A: Deterministic local planner on unrelated turn.
    let local_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "策略覆写测试书".to_string())],
                user_input: unrelated_turn.clone(),
                token_budget: 4_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("local policy override plan succeeds");

    // Verify compiled IR honors explicit decorators over heuristics.
    let compiled_entries = compiler_repo
        .list_compiled_entries(&["策略覆写测试书".to_string()])
        .await
        .unwrap();
    let rec1 = compiled_entries
        .iter()
        .find(|r| r.uid == 1)
        .expect("uid=1 compiled");
    let rec2 = compiled_entries
        .iter()
        .find(|r| r.uid == 2)
        .expect("uid=2 compiled");
    assert_eq!(rec1.role_kind, EntrySemanticRole::ProceduralSkill);
    assert_eq!(rec2.role_kind, EntrySemanticRole::DeclarativeEntity);

    let compiled_units = compiler_repo
        .list_compiled_units(&["策略覆写测试书".to_string()])
        .await
        .unwrap();
    let unit1 = compiled_units
        .iter()
        .find(|u| u.uid == 1)
        .expect("uid=1 unit compiled");
    let unit2 = compiled_units
        .iter()
        .find(|u| u.uid == 2)
        .expect("uid=2 unit compiled");
    assert_eq!(unit1.unit_kind, UnitKind::SkillDirective);
    assert_eq!(unit1.domain_slot, "turn_contract");
    assert_eq!(unit1.facet, "contract");
    assert_eq!(unit2.unit_kind, UnitKind::EntityFacet);
    assert_ne!(unit2.domain_slot, "turn_contract");

    let mandatory_start = local_res
        .brief
        .text
        .find("<mandatory_constraints>")
        .expect("<mandatory_constraints> must exist for @@policy:mandatory");
    let mandatory_end = local_res.brief.text[mandatory_start..]
        .find("</mandatory_constraints>")
        .map(|rel| mandatory_start + rel)
        .expect("</mandatory_constraints> closing tag must exist");
    let local_mandatory = &local_res.brief.text[mandatory_start..mandatory_end];

    assert!(
        local_mandatory.contains("POLICY_MANDATORY_OVERRIDE")
            && local_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("策略覆写测试书#1#")),
        "declarative entry decorated with @@policy:mandatory must pin inside <mandatory_constraints>:\n{}",
        local_res.brief.text
    );
    assert!(
        !local_mandatory.contains("POLICY_BACKGROUND_DEMOTED")
            && !local_res.brief.text.contains("POLICY_BACKGROUND_DEMOTED")
            && !local_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("策略覆写测试书#2#")),
        "imperative entry decorated with @@policy:background must NOT be pinned on unrelated turn:\n{}",
        local_res.brief.text
    );

    // Path B: LLM Reconstructor path (forgetful LLM drops all entries) — `@@policy:mandatory`
    // remains deterministically auto-pinned while `@@policy:background` is never auto-pinned.
    let forgetful_llm = MockCompilerLlm::new(|_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 40,
        })
    });

    let llm_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "策略覆写测试书".to_string())],
                user_input: unrelated_turn,
                token_budget: 4_000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&forgetful_llm),
        )
        .await
        .expect("llm policy override plan succeeds");

    let llm_mandatory_start = llm_res
        .brief
        .text
        .find("<mandatory_constraints>")
        .expect("<mandatory_constraints> must exist on LLM path for @@policy:mandatory");
    let llm_mandatory_end = llm_res.brief.text[llm_mandatory_start..]
        .find("</mandatory_constraints>")
        .map(|rel| llm_mandatory_start + rel)
        .expect("</mandatory_constraints> closing tag must exist on LLM path");
    let llm_mandatory = &llm_res.brief.text[llm_mandatory_start..llm_mandatory_end];

    assert!(
        llm_mandatory.contains("POLICY_MANDATORY_OVERRIDE")
            && llm_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("策略覆写测试书#1#")),
        "LLM path must keep @@policy:mandatory pinned in <mandatory_constraints>:\n{}",
        llm_res.brief.text
    );
    assert!(
        !llm_res.brief.text.contains("POLICY_BACKGROUND_DEMOTED")
            && !llm_res
                .brief
                .included_unit_ids
                .iter()
                .any(|id| id.starts_with("策略覆写测试书#2#")),
        "LLM path must never auto-pin @@policy:background entry:\n{}",
        llm_res.brief.text
    );

    // Path C: Positive control — when user explicitly asks about `旅行日志规范`, the
    // `@@policy:background` entry is still recalled as normal background lore (NOT mandatory).
    let relevant_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "策略覆写测试书".to_string())],
                user_input: "请介绍一下旅行日志规范的具体条目内容。".to_string(),
                token_budget: 4_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("relevant background recall succeeds");

    let rel_mandatory_start = relevant_res
        .brief
        .text
        .find("<mandatory_constraints>")
        .expect("<mandatory_constraints> must still exist for uid=1");
    let rel_mandatory_end = relevant_res.brief.text[rel_mandatory_start..]
        .find("</mandatory_constraints>")
        .map(|rel| rel_mandatory_start + rel)
        .expect("</mandatory_constraints> closing tag must exist");
    let rel_mandatory = &relevant_res.brief.text[rel_mandatory_start..rel_mandatory_end];

    assert!(
        relevant_res
            .brief
            .text
            .contains("POLICY_BACKGROUND_DEMOTED"),
        "@@policy:background entry must still be recallable on a relevant turn:\n{}",
        relevant_res.brief.text
    );
    assert!(
        !rel_mandatory.contains("POLICY_BACKGROUND_DEMOTED"),
        "@@policy:background entry must render as ordinary lore, NEVER inside <mandatory_constraints>:\n{}",
        relevant_res.brief.text
    );
}

#[tokio::test]
async fn v7_r1_p1_02_ambiguous_short_key_quarantine_consistent_across_regular_loaded_and_unloaded_router_lookup()
 {
    // Same ambiguous short-key entry (key `"风"`, no corroboration) tested end-to-end across:
    // (a) regular local retrieval,
    // (b) loaded candidate Router 1-Hop lookup (small book),
    // (c) unloaded coarse-prefilter Router 1-Hop lookup (large book > 250 entries where uid 999
    //     is excluded by `COARSE_MAX_QUARANTINED_ENTRIES = 40` and never pre-hydrated).
    let target_uid = 999_i64;
    let target_marker = "AMBIGUOUS_WIND_SWORDSMAN_999_MUST_NEVER_INJECT";
    let anchor_entry = make_entry(
        "歧义一致性大书",
        1,
        "凯尔希备忘",
        &["凯尔希"],
        "凯尔希在值班室翻阅一份关于边境异闻的残缺记录「ANCHOR_KALSIT_OK」。",
        false,
    );
    let target_ambiguous = make_entry(
        "歧义一致性大书",
        target_uid,
        "孤风剑客",
        &["风"],
        &format!("孤风剑客是隐居青岚剑宗的绝世剑手，成名招式为沧溟断风诀「{target_marker}」。"),
        false,
    );

    let user_input = "今天的风吹得窗棂作响，我和凯尔希在值班室安静喝茶。".to_string();

    // --- Paths (a) & (b): Small corpus where uid 999 IS loaded in `candidates_by_id` ---
    let small_wi = Arc::new(InMemoryWorldInfoRepo::default());
    let small_compiler = Arc::new(InMemoryWorldCompilerRepo::default());
    small_wi
        .put_book(
            "歧义一致性大书",
            1,
            vec![anchor_entry.clone(), target_ambiguous.clone()],
        )
        .await;
    let small_service = WorldCompilerService::new(small_wi, small_compiler.clone());

    // (a) Regular retrieval path
    let regular_res = small_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "歧义一致性大书".to_string())],
                user_input: user_input.clone(),
                token_budget: 4_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("regular retrieval succeeds");
    assert!(regular_res.brief.text.contains("ANCHOR_KALSIT_OK"));
    assert!(
        !regular_res.brief.text.contains(target_marker)
            && !regular_res
                .admitted_entry_keys
                .contains(&("歧义一致性大书".to_string(), target_uid)),
        "Path (a) regular retrieval must quarantine uncorroborated ambiguous key `风`: {:?}",
        regular_res.admitted_entry_keys
    );
    assert!(
        regular_res
            .trace
            .ambiguous_quarantined_refs
            .iter()
            .any(|r| r.contains("#999[key=风]")),
        "Path (a) must record ambiguous quarantine ref: {:?}",
        regular_res.trace.ambiguous_quarantined_refs
    );

    // (b) Loaded candidate Router 1-Hop lookup
    let small_anchor_uid = small_compiler
        .list_compiled_units_for_entries(&[("歧义一致性大书".to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let small_anchor_clone = small_anchor_uid.clone();
    let lookup_llm_loaded = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [small_anchor_clone],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "lookup_queries": ["沧溟断风诀"],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 45,
        })
    });
    let loaded_router_res = small_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "歧义一致性大书".to_string())],
                user_input: user_input.clone(),
                token_budget: 4_000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&lookup_llm_loaded),
        )
        .await
        .expect("loaded router lookup plan succeeds");
    assert!(loaded_router_res.brief.text.contains("ANCHOR_KALSIT_OK"));
    assert!(
        !loaded_router_res.brief.text.contains(target_marker)
            && !loaded_router_res
                .admitted_entry_keys
                .contains(&("歧义一致性大书".to_string(), target_uid)),
        "Path (b) loaded Router 1-hop lookup must block quarantined ambiguous key `风`: {:?}",
        loaded_router_res.admitted_entry_keys
    );
    assert!(
        loaded_router_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("router_1hop_inadmissible_rejected")
                && d.contains("ambiguous_key_quarantine_enforced")),
        "Path (b) must log quarantine rejection: {:?}",
        loaded_router_res.trace.diagnostics
    );

    // --- Path (c): Large corpus (> 250 entries) where uid 999 is UNLOADED during coarse prefilter ---
    let large_wi = Arc::new(InMemoryWorldInfoRepo::default());
    let large_compiler = Arc::new(InMemoryWorldCompilerRepo::default());
    let mut large_entries = Vec::with_capacity(270);
    large_entries.push(anchor_entry);
    // 50 earlier ambiguous entries with key `"风"` (`uid = 2..=51`) saturate the 40-entry
    // `COARSE_MAX_QUARANTINED_ENTRIES` hydration budget so `uid = 999` stays completely unloaded!
    for uid in 2..=51_i64 {
        large_entries.push(make_entry(
            "歧义一致性大书",
            uid,
            &format!("风系旁支条目{uid}"),
            &["风"],
            &format!("风系旁支第{uid}号无关联旁白记录。"),
            false,
        ));
    }
    // Additional neutral entries (`uid = 52..=265`) push total compiled units > 250 to activate
    // the large-corpus coarse-prefilter path.
    for uid in 52..=265_i64 {
        large_entries.push(make_entry(
            "歧义一致性大书",
            uid,
            &format!("远洋港口档案{uid}"),
            &[&format!("港口编号{uid}")],
            &format!("南境贸易港第{uid}号年度货物清单与泊位调度摘要。"),
            false,
        ));
    }
    large_entries.push(target_ambiguous);
    large_wi.put_book("歧义一致性大书", 1, large_entries).await;

    let large_service = WorldCompilerService::new(large_wi, large_compiler.clone());
    large_service
        .compile_books(
            &["歧义一致性大书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("large corpus compile succeeds");

    let large_anchor_uid = large_compiler
        .list_compiled_units_for_entries(&[("歧义一致性大书".to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let captured_slate = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured_clone = Arc::clone(&captured_slate);
    let large_anchor_clone = large_anchor_uid.clone();
    let lookup_llm_unloaded = MockCompilerLlm::new(move |req| {
        *captured_clone.lock().unwrap() = extract_slate_unit_ids(&req.user_prompt);
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [large_anchor_clone],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "lookup_queries": ["沧溟断风诀"],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 220,
            completion_tokens: 50,
        })
    });

    let unloaded_router_res = large_service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, "歧义一致性大书".to_string())],
                user_input,
                token_budget: 4_000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&lookup_llm_unloaded),
        )
        .await
        .expect("unloaded router lookup plan succeeds");

    // Verify uid 999 was genuinely NOT pre-loaded into the Router slate before 1-hop lookup.
    let slate_ids = captured_slate.lock().unwrap().clone();
    assert!(
        !slate_ids
            .iter()
            .any(|id| id.starts_with("歧义一致性大书#999#")),
        "fixture must keep uid 999 unloaded prior to Router 1-hop lookup: {slate_ids:?}"
    );
    assert!(unloaded_router_res.brief.text.contains("ANCHOR_KALSIT_OK"));
    assert!(
        !unloaded_router_res.brief.text.contains(target_marker)
            && !unloaded_router_res
                .admitted_entry_keys
                .contains(&("歧义一致性大书".to_string(), target_uid)),
        "Path (c) unloaded Router 1-hop lookup must NEVER bypass ambiguity quarantine: {:?}",
        unloaded_router_res.admitted_entry_keys
    );
    assert!(
        unloaded_router_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("router_1hop_inadmissible_rejected")
                && d.contains("ambiguous_key_quarantine_enforced")),
        "Path (c) must log quarantine rejection for unloaded candidate: {:?}",
        unloaded_router_res.trace.diagnostics
    );
}

#[tokio::test]
async fn v7_r1_p1_03_chunked_1200_token_global_mandatory_contract_never_auto_pins_local_or_llm() {
    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Build a ~1,200-token Global blue-light contract decorated with `@@policy:mandatory_constraint`
    // and split via 6 Markdown headings into 6 units of ~200 tokens each (< 320 tokens per unit!).
    let mut sections = Vec::with_capacity(6);
    for idx in 1..=6 {
        let body = format!(
            "每回合必须严格核对第{idx}卷全局编年史归档条款、时间轴对齐校验码、器物编号索引以及跨章注释格式细则，确保全部段落遵循统一编目规范。"
        )
        .repeat(4);
        sections.push(format!(
            "## 全局编纂铁律第{idx}章\n{body}\n长契约标记「CHUNKED_GLOBAL_1200_SEC_{idx}」。"
        ));
    }
    let chunked_global_body = sections.join("\n\n");
    let mut oversized_chunked_global = make_entry(
        "全局长契约书",
        100,
        "全局长篇铁律手册",
        &[],
        &chunked_global_body,
        true,
    );
    oversized_chunked_global.decorators = vec!["@@policy:mandatory_constraint".to_string()];
    refresh_entry_derived_fields(&mut oversized_chunked_global, false);

    // Compact Global blue-light contract (<= 320 tokens total) as positive control.
    let mut compact_global = make_entry(
        "全局长契约书",
        101,
        "全局紧凑契约",
        &[],
        "每次回复必须保留统一纪元时间戳「COMPACT_GLOBAL_CONTRACT_OK」。",
        true,
    );
    compact_global.decorators = vec!["@@policy:mandatory_constraint".to_string()];
    refresh_entry_derived_fields(&mut compact_global, false);

    // Ordinary scene character so the turn has a normal foreground target.
    let scene_char = make_entry(
        "当前角色书",
        1,
        "塞蕾娜",
        &["塞蕾娜"],
        "塞蕾娜在港口茶室里泡着红茶「SCENE_SERENA_OK」。",
        false,
    );

    wi_repo
        .put_book(
            "全局长契约书",
            1,
            vec![oversized_chunked_global.clone(), compact_global.clone()],
        )
        .await;
    wi_repo.put_book("当前角色书", 1, vec![scene_char]).await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    service
        .compile_books(
            &["全局长契约书".to_string(), "当前角色书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("compile succeeds");

    // Verify the fixture truly compiled into 6 turn_contract units, each < 320 tokens, totaling > 900 (~1,200) tokens.
    let chunked_units = compiler_repo
        .list_compiled_units_for_entries(&[("全局长契约书".to_string(), 100)])
        .await
        .unwrap();
    assert_eq!(
        chunked_units.len(),
        6,
        "fixture must split into 6 Markdown heading units, got {}",
        chunked_units.len()
    );
    let unit_token_sum: usize = chunked_units.iter().map(|u| u.token_count).sum();
    assert!(
        unit_token_sum >= 900 && oversized_chunked_global.token_count >= 900,
        "total entry tokens must be ~1,200 (> 900), got sum={unit_token_sum}, header={}",
        oversized_chunked_global.token_count
    );
    for u in &chunked_units {
        assert_eq!(u.domain_slot, "turn_contract");
        assert!(
            u.token_count < 320,
            "every single chunk must be < 320 tokens so old per-unit check would have leaked, got {} on {}",
            u.token_count,
            u.unit_id
        );
    }

    let unrelated_turn = "傍晚我在港口茶室与塞蕾娜闲聊喝茶。".to_string();

    // 1. Local path: 1,200-token chunked Global contract must NEVER auto-pin into <mandatory_constraints>.
    let local_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![
                    (WorldBookScope::Character, "当前角色书".to_string()),
                    (WorldBookScope::Global, "全局长契约书".to_string()),
                ],
                user_input: unrelated_turn.clone(),
                token_budget: 6_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("local plan succeeds");

    assert!(local_res.brief.text.contains("SCENE_SERENA_OK"));
    assert!(
        local_res.brief.text.contains("COMPACT_GLOBAL_CONTRACT_OK"),
        "compact global contract (<= 320 total tokens) must still auto-pin:\n{}",
        local_res.brief.text
    );
    assert!(
        !local_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("全局长契约书#100#"))
            && !local_res.brief.text.contains("CHUNKED_GLOBAL_1200_SEC_"),
        "Local path must NEVER auto-pin 1,200-token chunked Global turn_contract into <mandatory_constraints>:\nids={:?}\n{}",
        local_res.brief.included_unit_ids,
        local_res.brief.text
    );

    // 2. LLM path (forgetful Reconstructor selects only Serena): still NEVER auto-pins uid 100!
    let serena_uid = compiler_repo
        .list_compiled_units_for_entries(&[("当前角色书".to_string(), 1)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();
    let serena_clone = serena_uid.clone();
    let forgetful_llm = MockCompilerLlm::new(move |_| {
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [serena_clone],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 45,
        })
    });

    let llm_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![
                    (WorldBookScope::Character, "当前角色书".to_string()),
                    (WorldBookScope::Global, "全局长契约书".to_string()),
                ],
                user_input: unrelated_turn,
                token_budget: 6_000,
                use_llm_reconstructor: true,
                enable_atomic_closure: true,
                ..Default::default()
            },
            Some(&forgetful_llm),
        )
        .await
        .expect("llm plan succeeds");

    assert!(llm_res.brief.text.contains("SCENE_SERENA_OK"));
    assert!(
        llm_res.brief.text.contains("COMPACT_GLOBAL_CONTRACT_OK"),
        "LLM path must keep compact global contract pinned:\n{}",
        llm_res.brief.text
    );
    assert!(
        !llm_res
            .brief
            .included_unit_ids
            .iter()
            .any(|id| id.starts_with("全局长契约书#100#"))
            && !llm_res.brief.text.contains("CHUNKED_GLOBAL_1200_SEC_"),
        "LLM path must NEVER auto-pin 1,200-token chunked Global turn_contract into <mandatory_constraints>:\nids={:?}\n{}",
        llm_res.brief.included_unit_ids,
        llm_res.brief.text
    );
}

#[tokio::test]
async fn v7_r1_p1_04_stale_vector_hash_discarded_and_blocks_unrelated_topic_and_global_skill_bypass()
 {
    use crate::services::embedding_service::EmbeddingService;
    use crate::services::world_info_engine_service::entry_vector_hash;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
        RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorMatch,
        VectorMetadata, VectorRecord, VectorRepository, VectorScope,
    };

    struct StubRemoteEmbed;
    #[async_trait]
    impl RemoteEmbeddingRepository for StubRemoteEmbed {
        async fn embed(
            &self,
            _req: RemoteEmbeddingRequest,
        ) -> Result<RemoteEmbeddingBatch, DomainError> {
            Err(DomainError::InternalError("unused".into()))
        }
        async fn list_models(
            &self,
            _catalog: RemoteEmbeddingCatalog,
        ) -> Result<Vec<Value>, DomainError> {
            Ok(Vec::new())
        }
    }

    struct FixedLocalEmbed;
    #[async_trait]
    impl LocalEmbeddingRepository for FixedLocalEmbed {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            Ok(req.texts.iter().map(|_| vec![1.0_f32, 0.0_f32]).collect())
        }
    }

    struct StaleVectorRepo {
        hashes: Vec<i64>,
        matches: Vec<VectorMatch>,
    }

    #[async_trait]
    impl VectorRepository for StaleVectorRepo {
        async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
            if scope.collection_id == "wi:全局语义书" {
                Ok(self.hashes.clone())
            } else {
                Ok(Vec::new())
            }
        }
        async fn upsert(
            &self,
            _scope: &VectorScope,
            _records: Vec<VectorRecord>,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn delete_hashes(
            &self,
            _scope: &VectorScope,
            _hashes: &[i64],
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn query(
            &self,
            scope: &VectorScope,
            _embedding: Vec<f32>,
            limit: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            if scope.collection_id == "wi:全局语义书" {
                Ok(self.matches.iter().take(limit).cloned().collect())
            } else {
                Ok(Vec::new())
            }
        }
        async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn purge_all(&self) -> Result<(), DomainError> {
            Ok(())
        }
    }

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());

    // Version 1 (Topic A: astronomy/navigation) — compute the old vector hashes stored in redb.
    let old_lore_v1 = make_entry(
        "全局语义书",
        10,
        "深渊星象仪",
        &["星象仪"],
        "深渊星象仪是古代航海家测定赤纬与北极星方位的青铜天文仪器。",
        false,
    );
    let old_mech_v1 = make_entry(
        "全局语义书",
        11,
        "玩法机制：星位校准检定",
        &["星位校准"],
        "玩法机制：使用深渊星象仪进行天文导航时，投掷 1d20 判定星位校准精度。",
        false,
    );
    let stale_hash_10 = entry_vector_hash(10, &old_lore_v1.content_sha256);
    let stale_hash_11 = entry_vector_hash(11, &old_mech_v1.content_sha256);

    // Version 2 (same UIDs 10 & 11, completely rewritten to unrelated Topic B: French baking!).
    let live_lore_v2 = make_entry(
        "全局语义书",
        10,
        "法式可颂配方",
        &["可颂配方"],
        "法式可颂使用低温发酵黄油叠酥二十七层，烘烤十八分钟出炉「TOPIC_B_BAKERY_LORE」。",
        false,
    );
    let mut live_mech_v2 = make_entry(
        "全局语义书",
        11,
        "玩法机制：甜点烘焙评分",
        &["烘焙评分"],
        "玩法机制：烘焙评分检定依据可颂酥皮层数与焦糖色泽结算分数「TOPIC_B_BAKERY_MECH」。",
        false,
    );
    live_mech_v2.decorators = vec!["@@policy:mechanics".to_string()];
    refresh_entry_derived_fields(&mut live_mech_v2, false);

    // Fresh valid Topic A control entry (uid 12) whose vector hash DOES match live content_sha256.
    let fresh_valid_entry = make_entry(
        "全局语义书",
        12,
        "远洋星图手记",
        &["远洋星图"],
        "古航海员的星图手记详述了极星高度角与洋流换算表「FRESH_VALID_TOPIC_A_OK」。",
        false,
    );
    let fresh_hash_12 = entry_vector_hash(12, &fresh_valid_entry.content_sha256);

    assert_ne!(
        stale_hash_10,
        entry_vector_hash(10, &live_lore_v2.content_sha256)
    );
    assert_ne!(
        stale_hash_11,
        entry_vector_hash(11, &live_mech_v2.content_sha256)
    );

    // Persist live Topic B entries + fresh control entry, and compile IR to live Topic B.
    wi_repo
        .put_book(
            "全局语义书",
            2,
            vec![live_lore_v2, live_mech_v2, fresh_valid_entry],
        )
        .await;

    let vector_repo = Arc::new(StaleVectorRepo {
        hashes: vec![stale_hash_10, stale_hash_11, fresh_hash_12],
        matches: vec![
            VectorMatch {
                metadata: VectorMetadata {
                    hash: stale_hash_11,
                    text: "11".to_string(),
                    index: 11,
                },
                score: 0.96, // > 0.72 global skill vector threshold if unguarded!
            },
            VectorMatch {
                metadata: VectorMetadata {
                    hash: stale_hash_10,
                    text: "10".to_string(),
                    index: 10,
                },
                score: 0.92,
            },
            VectorMatch {
                metadata: VectorMetadata {
                    hash: fresh_hash_12,
                    text: "12".to_string(),
                    index: 12,
                },
                score: 0.84,
            },
        ],
    });
    let ios_policy =
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
    let embedding_service = Arc::new(EmbeddingService::new(
        Arc::new(StubRemoteEmbed),
        Arc::new(FixedLocalEmbed),
        Arc::new(TestSecretRepository::with_entries(&[])),
        ios_policy,
    ));

    let service = WorldCompilerService::new(wi_repo, compiler_repo)
        .with_vector_recall(vector_repo, embedding_service);
    service
        .compile_books(
            &["全局语义书".to_string()],
            &CompileBooksOptions::default(),
            None,
        )
        .await
        .expect("IR refreshes to Topic B");

    // User queries Topic A (astronomy/navigation) — zero literal overlap with Topic B baking.
    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Global, "全局语义书".to_string())],
                user_input: "古代船长是怎样通过天文观测判断夜间航向的？".to_string(),
                token_budget: 4_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("plan with stale vector repo succeeds");

    assert!(
        res.trace
            .diagnostics
            .iter()
            .any(|d| d.contains("vector: discarded 2 stale vector hit(s) (content hash mismatch)")),
        "expected stale vector discard diagnostic for 2 stale hits, got: {:?}",
        res.trace.diagnostics
    );
    assert!(
        !res.brief.text.contains("TOPIC_B_BAKERY_LORE")
            && !res
                .admitted_entry_keys
                .contains(&("全局语义书".to_string(), 10)),
        "stale Topic A vector must NEVER score or inject rewritten Topic B lore:\n{}",
        res.brief.text
    );
    assert!(
        !res.brief.text.contains("TOPIC_B_BAKERY_MECH")
            && !res
                .admitted_entry_keys
                .contains(&("全局语义书".to_string(), 11)),
        "stale Topic A vector (0.96) must NEVER bypass Global non-contract skill gate for Topic B mechanics:\n{}",
        res.brief.text
    );
    assert!(
        res.brief.text.contains("FRESH_VALID_TOPIC_A_OK")
            && res
                .admitted_entry_keys
                .contains(&("全局语义书".to_string(), 12)),
        "fresh entry whose vector hash matches live content_sha256 must still recall cleanly:\n{}",
        res.brief.text
    );
}

#[tokio::test]
async fn v7_r1_p2_02_persisted_unit_exclusive_group_drift_heals_via_forced_uids_without_full_book_reread()
 {
    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let book = "漂移自愈测试书";

    let mut entry_1 = make_entry(
        book,
        1,
        "战斗姿态规则",
        &["战斗姿态"],
        "进入战斗姿态时必须声明站位与护甲阈值「DRIFTED_GROUP_ENTRY_1」。",
        false,
    );
    entry_1.inclusion_group = "custom_group:combat".to_string();
    refresh_entry_derived_fields(&mut entry_1, false);

    let entry_2 = make_entry(
        book,
        2,
        "星港补给站",
        &["星港补给站"],
        "星港补给站常年储备液氢燃料与维修备件「UNTOUCHED_ENTRY_2」。",
        false,
    );
    let entry_3 = make_entry(
        book,
        3,
        "旧港灯塔",
        &["旧港灯塔"],
        "旧港灯塔在雾季每五分钟旋转一周「UNTOUCHED_ENTRY_3」。",
        false,
    );
    let entry_4 = make_entry(
        book,
        4,
        "北境商队",
        &["北境商队"],
        "北境商队每月十五日穿过雪线抵达商埠「UNTOUCHED_ENTRY_4」。",
        false,
    );

    wi_repo
        .inner
        .put_book(book, 1, vec![entry_1.clone(), entry_2, entry_3, entry_4])
        .await;

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone());
    service
        .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
        .await
        .expect("initial compile succeeds");

    // Verify healthy baseline first: uid 1 has `exclusive_group == "custom_group:combat"`.
    let baseline_units = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap();
    assert!(!baseline_units.is_empty());
    assert!(
        baseline_units
            .iter()
            .all(|u| u.exclusive_group == "custom_group:combat")
    );

    // Tamper ONLY persisted Unit's `exclusive_group` while keeping Header, Entry fingerprint,
    // Entry content_sha256, and Book Manifest 100% matching!
    {
        let mut units_guard = compiler_repo.units.lock().await;
        for unit in units_guard.values_mut() {
            if unit.book_name == book && unit.uid == 1 {
                unit.exclusive_group = "stale_drifted_group".to_string();
            }
        }
    }

    // Confirm Header/Entry fingerprint & Manifest still match (so warm no-op would skip without forced_uids).
    let rec_1 = compiler_repo
        .list_compiled_entries_for_keys(&[(book.to_string(), 1)])
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(rec_1.content_sha256, entry_1.content_sha256);
    assert_eq!(
        rec_1.input_fingerprint,
        compute_entry_compile_fingerprint(&entry_1)
    );

    wi_repo.reset_counts();
    let publish_before = compiler_repo.publish_call_count();

    // Turn 1: `plan_world_context` detects persisted Unit `exclusive_group` drift on uid 1 and
    // calls `compile_books_with_forced_uids` to heal ONLY uid 1 without full-book reread.
    let turn1 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我们在星港补给站清点燃料库存。".to_string(),
                token_budget: 4_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("turn 1 self-healing plan succeeds");
    assert!(turn1.brief.text.contains("UNTOUCHED_ENTRY_2"));

    // Persisted Unit `exclusive_group` must now be genuinely repaired in storage.
    let repaired_units = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap();
    assert!(!repaired_units.is_empty());
    assert!(
        repaired_units
            .iter()
            .all(|u| u.exclusive_group == "custom_group:combat"),
        "compile_books_with_forced_uids must genuinely heal persisted unit exclusive_group: {repaired_units:?}"
    );
    assert_eq!(
        compiler_repo.publish_call_count(),
        publish_before + 1,
        "exactly one targeted snapshot publish should repair the drifted book"
    );

    // Untouched entries (uids 2, 3, 4) must NEVER trigger a full-book body reread!
    assert_eq!(
        wi_repo.list_entries_calls.load(Ordering::SeqCst),
        0,
        "targeted drift repair must not fall back to list_entries full-book read"
    );
    assert_eq!(
        wi_repo.list_entries_for_books_calls.load(Ordering::SeqCst),
        0,
        "targeted drift repair must not call list_entries_for_books"
    );
    let fetched_keys = wi_repo.fetched_entry_keys.lock().await.clone();
    assert!(
        fetched_keys.contains(&(book.to_string(), 1)),
        "drifted uid 1 must be fetched for targeted recompilation: {fetched_keys:?}"
    );
    assert!(
        !fetched_keys.iter().any(|(_, uid)| *uid != 1),
        "untouched entries (2, 3, 4) must NOT be re-read during targeted drift repair: {fetched_keys:?}"
    );

    // Turn 2: Second check must see ZERO drift (zero publishes, zero body reads!).
    wi_repo.reset_counts();
    let publish_after_heal = compiler_repo.publish_call_count();
    let turn2 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我们在星港补给站清点燃料库存。".to_string(),
                token_budget: 4_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("turn 2 warm check succeeds");
    assert!(turn2.brief.text.contains("UNTOUCHED_ENTRY_2"));
    assert_eq!(
        compiler_repo.publish_call_count(),
        publish_after_heal,
        "second turn after repair must have zero drift and zero republishes"
    );
    assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        wi_repo.list_entries_for_books_calls.load(Ordering::SeqCst),
        0
    );
    assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn v7_r2_p1_02_excluded_entry_refs_blocks_forced_and_compact_blue_light_duplication() {
    struct CountingDynamicEjsEvaluator {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl WorldEntryRuntimeEvaluator for CountingDynamicEjsEvaluator {
        async fn evaluate_entry(&self, entry: &WorldEntry) -> Result<String, ApplicationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(format!(
                "动态前置脚本已执行「EXCLUDED_GEN_BEFORE_EJS_EVALUATED#{}」",
                entry.uid
            ))
        }
    }

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let book = "前置后置排重测试书";

    // (1) Enabled `[GENERATE:BEFORE]` green-light entry with dynamic EJS & exact keyword,
    //     also injected via `forced_refs` to try forcing admission.
    let gen_before_ejs = make_entry(
        book,
        1,
        "[GENERATE:BEFORE] 秘境机关前置脚本",
        &["秘境机关"],
        "<% if (getvar('secret_gate_open')) { %>秘境机关前置已开启「EXCLUDED_GEN_BEFORE_OPEN」<% } else { %>秘境机关前置已锁定「EXCLUDED_GEN_BEFORE_CLOSED」<% } %>",
        false,
    );

    // (2) Enabled `[GENERATE:AFTER]` compact blue-light `turn_contract` entry.
    let gen_after_contract = make_entry(
        book,
        2,
        "[GENERATE:AFTER] 旁白格式契约",
        &[],
        "每次回复必须以【旅行日志】开头，并使用第二人称。",
        true,
    );

    // (3) Ordinary non-excluded blue-light control entry.
    let control_blue_light = make_entry(
        book,
        3,
        "雾港灯塔设定",
        &[],
        "雾港灯塔终年亮着琥珀色信号灯，所有远航船只入港前都需核对潮汐钟「CONTROL_BLUE_LIGHT_OK」。",
        true,
    );

    let excluded_refs: HashSet<String> = HashSet::from([
        gen_before_ejs.canonical_ref(),
        gen_after_contract.canonical_ref(),
    ]);
    assert_eq!(
        gen_before_ejs.canonical_ref(),
        format!("worldinfo:{book}#1")
    );
    assert_eq!(
        gen_after_contract.canonical_ref(),
        format!("worldinfo:{book}#2")
    );

    wi_repo
        .put_book(
            book,
            1,
            vec![
                gen_before_ejs.clone(),
                gen_after_contract.clone(),
                control_blue_light.clone(),
            ],
        )
        .await;

    let service = WorldCompilerService::new(wi_repo, compiler_repo.clone());
    service
        .compile_books(&[book.to_string()], &CompileBooksOptions::default(), None)
        .await
        .expect("compile succeeds");

    // Verify compiled IR baseline: entry 1 requires dynamic EJS eval, entry 2 is a compact
    // `turn_contract`, and entry 3 is a regular non-contract blue-light entry.
    let entry_1_rec = compiler_repo
        .list_compiled_entries_for_keys(&[(book.to_string(), 1)])
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("entry 1 compiled");
    assert_eq!(entry_1_rec.audience, EntryAudience::Foreground);
    assert!(
        entry_1_rec.requires_runtime_eval,
        "entry 1 must be recognized as dynamic EJS"
    );

    let entry_2_units = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap();
    assert!(!entry_2_units.is_empty());
    assert!(
        entry_2_units
            .iter()
            .all(|u| u.domain_slot == "turn_contract"),
        "entry 2 must compile to compact blue-light turn_contract: {entry_2_units:?}"
    );

    let control_uid = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 3)])
        .await
        .unwrap()[0]
        .unit_id
        .clone();

    let mut forced_refs = HashSet::new();
    forced_refs.insert((book.to_string(), "1".to_string()));
    let user_input = "我们靠近雾港灯塔下的秘境机关，准备翻看旅行日志记录。".to_string();

    // 1. Local path with `excluded_entry_refs`: entries 1 & 2 must never appear in
    //    `<scene_brief>` or trigger dynamic EJS; control entry 3 recalls normally.
    let local_eval = CountingDynamicEjsEvaluator {
        calls: AtomicUsize::new(0),
    };
    let local_res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: user_input.clone(),
                token_budget: 4_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                forced_refs: forced_refs.clone(),
                excluded_entry_refs: excluded_refs.clone(),
                ..Default::default()
            },
            None,
            Some(&local_eval),
        )
        .await
        .expect("local plan with excluded_entry_refs succeeds");

    assert_eq!(
        local_eval.calls.load(Ordering::SeqCst),
        0,
        "Local path must NEVER invoke dynamic EJS evaluator for excluded forced entry"
    );
    assert!(
        !local_res.brief.text.contains("EXCLUDED_GEN_BEFORE_")
            && !local_res.brief.text.contains("【旅行日志】")
            && !local_res
                .admitted_entry_keys
                .contains(&(book.to_string(), 1))
            && !local_res
                .admitted_entry_keys
                .contains(&(book.to_string(), 2)),
        "Local path must exclude both canonical_ref entries from <scene_brief> and admitted keys:\nadmitted={:?}\n{}",
        local_res.admitted_entry_keys,
        local_res.brief.text
    );
    assert!(
        local_res.brief.text.contains("CONTROL_BLUE_LIGHT_OK")
            && local_res
                .admitted_entry_keys
                .contains(&(book.to_string(), 3)),
        "Local path must still recall non-excluded blue-light control entry:\nadmitted={:?}\n{}",
        local_res.admitted_entry_keys,
        local_res.brief.text
    );

    // 2. LLM path (with Router 1-Hop `lookup_queries` explicitly probing both excluded entries):
    //    entries 1 & 2 must stay absent from both slate and `<scene_brief>`, EJS calls == 0,
    //    and control entry 3 recalls normally.
    let llm_eval = CountingDynamicEjsEvaluator {
        calls: AtomicUsize::new(0),
    };
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls_clone = Arc::clone(&llm_calls);
    let captured_slate = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured_slate_clone = Arc::clone(&captured_slate);
    let control_uid_clone = control_uid.clone();
    let lookup_llm = MockCompilerLlm::new(move |req| {
        llm_calls_clone.fetch_add(1, Ordering::SeqCst);
        *captured_slate_clone.lock().unwrap() = extract_slate_unit_ids(&req.user_prompt);
        Ok(CompilerLlmResponse {
            text: json!({
                "rejected_false_positives": [],
                "selected_world_facts": [control_uid_clone],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "lookup_queries": ["秘境机关", "旅行日志"],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            prompt_tokens: 180,
            completion_tokens: 55,
        })
    });

    let llm_res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: user_input.clone(),
                token_budget: 4_000,
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: false,
                enable_atomic_closure: true,
                forced_refs: forced_refs.clone(),
                excluded_entry_refs: excluded_refs,
                ..Default::default()
            },
            Some(&lookup_llm),
            Some(&llm_eval),
        )
        .await
        .expect("llm plan with excluded_entry_refs and lookup_queries succeeds");

    assert_eq!(
        llm_calls.load(Ordering::SeqCst),
        1,
        "LLM Reconstructor must execute so Router 1-Hop lookup_queries is genuinely exercised"
    );
    let slate_ids = captured_slate.lock().unwrap().clone();
    assert!(
        !slate_ids.iter().any(|id| {
            id.starts_with(&format!("{book}#1#")) || id.starts_with(&format!("{book}#2#"))
        }),
        "excluded entries must never enter the Reconstructor candidate slate: {slate_ids:?}"
    );
    assert!(
        llm_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("router_1hop_lookup") && d.contains("added_units=0")),
        "Router 1-Hop lookup_queries must add 0 units for excluded entries: {:?}",
        llm_res.trace.diagnostics
    );
    assert_eq!(
        llm_eval.calls.load(Ordering::SeqCst),
        0,
        "LLM path must NEVER invoke dynamic EJS evaluator for excluded forced entry"
    );
    assert!(
        !llm_res.brief.text.contains("EXCLUDED_GEN_BEFORE_")
            && !llm_res.brief.text.contains("【旅行日志】")
            && !llm_res.admitted_entry_keys.contains(&(book.to_string(), 1))
            && !llm_res.admitted_entry_keys.contains(&(book.to_string(), 2)),
        "LLM + 1-Hop lookup path must exclude both canonical_ref entries from <scene_brief> and admitted keys:\nadmitted={:?}\n{}",
        llm_res.admitted_entry_keys,
        llm_res.brief.text
    );
    assert!(
        llm_res.brief.text.contains("CONTROL_BLUE_LIGHT_OK")
            && llm_res.admitted_entry_keys.contains(&(book.to_string(), 3)),
        "LLM path must still recall non-excluded blue-light control entry:\nadmitted={:?}\n{}",
        llm_res.admitted_entry_keys,
        llm_res.brief.text
    );

    // 3. Positive control (empty `excluded_entry_refs`): proves both entries WOULD have been
    //    admitted and entry 1's dynamic EJS WOULD have been evaluated without exclusion.
    let baseline_eval = CountingDynamicEjsEvaluator {
        calls: AtomicUsize::new(0),
    };
    let baseline_res = service
        .plan_world_context_with_evaluator(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input,
                token_budget: 4_000,
                use_llm_reconstructor: false,
                enable_atomic_closure: true,
                forced_refs,
                excluded_entry_refs: HashSet::new(),
                ..Default::default()
            },
            None,
            Some(&baseline_eval),
        )
        .await
        .expect("baseline plan without excluded_entry_refs succeeds");

    assert!(
        baseline_eval.calls.load(Ordering::SeqCst) >= 1,
        "without exclusion, forced dynamic EJS entry must be evaluated"
    );
    assert!(
        baseline_res
            .brief
            .text
            .contains("EXCLUDED_GEN_BEFORE_EJS_EVALUATED#1")
            && baseline_res.brief.text.contains("【旅行日志】")
            && baseline_res.brief.text.contains("CONTROL_BLUE_LIGHT_OK"),
        "without exclusion, all three entries should appear in <scene_brief>:\n{}",
        baseline_res.brief.text
    );
}

// ============================================================================
// Wave 2A: Unit-Level Dense Vector Recall, Stepped Expansion, Metadata Hash
// Invalidation, and LocalEmbeddingModel Isolation Tests
// ============================================================================

struct TestStubRemoteEmbedRepo;

#[async_trait]
impl tt_ports::repositories::vector_repository::RemoteEmbeddingRepository
    for TestStubRemoteEmbedRepo
{
    async fn embed(
        &self,
        _req: tt_ports::repositories::vector_repository::RemoteEmbeddingRequest,
    ) -> Result<tt_ports::repositories::vector_repository::RemoteEmbeddingBatch, DomainError> {
        Err(DomainError::InternalError("unused in unit tests".into()))
    }

    async fn list_models(
        &self,
        _catalog: tt_ports::repositories::vector_repository::RemoteEmbeddingCatalog,
    ) -> Result<Vec<Value>, DomainError> {
        Ok(Vec::new())
    }
}

struct ClosureLocalEmbedRepo<F>
where
    F: Fn(tt_ports::repositories::vector_repository::LocalEmbeddingModel, &str, bool) -> Vec<f32>
        + Send
        + Sync,
{
    embed_fn: F,
    recorded_models: std::sync::Mutex<
        Vec<(
            tt_ports::repositories::vector_repository::LocalEmbeddingModel,
            bool,
        )>,
    >,
}

impl<F> ClosureLocalEmbedRepo<F>
where
    F: Fn(tt_ports::repositories::vector_repository::LocalEmbeddingModel, &str, bool) -> Vec<f32>
        + Send
        + Sync,
{
    fn new(embed_fn: F) -> Self {
        Self {
            embed_fn,
            recorded_models: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn take_recorded_models(
        &self,
    ) -> Vec<(
        tt_ports::repositories::vector_repository::LocalEmbeddingModel,
        bool,
    )> {
        std::mem::take(&mut *self.recorded_models.lock().unwrap())
    }
}

#[async_trait]
impl<F> tt_ports::repositories::vector_repository::LocalEmbeddingRepository
    for ClosureLocalEmbedRepo<F>
where
    F: Fn(tt_ports::repositories::vector_repository::LocalEmbeddingModel, &str, bool) -> Vec<f32>
        + Send
        + Sync,
{
    async fn embed(
        &self,
        req: tt_ports::repositories::vector_repository::LocalEmbeddingRequest,
    ) -> Result<Vec<Vec<f32>>, DomainError> {
        self.recorded_models
            .lock()
            .unwrap()
            .push((req.model, req.is_query));
        Ok(req
            .texts
            .iter()
            .map(|text| (self.embed_fn)(req.model, text, req.is_query))
            .collect())
    }
}

type VectorScopeKey = (String, String, String);
type VectorRecordBucket = HashMap<i64, tt_ports::repositories::vector_repository::VectorRecord>;
type VectorDimensionStore = HashMap<usize, VectorRecordBucket>;

#[derive(Default)]
struct InMemoryCosineVectorRepo {
    // Keyed by (collection_id, source, profile) -> dimension -> hash -> VectorRecord,
    // matching real `NamespacedRedbVectorRepository` dimension-partition semantics.
    records: Mutex<HashMap<VectorScopeKey, VectorDimensionStore>>,
    query_limits: Mutex<Vec<(String, usize)>>,
}

impl InMemoryCosineVectorRepo {
    fn scope_key(
        scope: &tt_ports::repositories::vector_repository::VectorScope,
    ) -> (String, String, String) {
        (
            scope.collection_id.clone(),
            scope.source.clone(),
            scope.profile.clone(),
        )
    }

    async fn recorded_query_limits(&self) -> Vec<(String, usize)> {
        self.query_limits.lock().await.clone()
    }
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0_f32;
    let mut na = 0.0_f32;
    let mut nb = 0.0_f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= f32::EPSILON {
        0.0
    } else {
        dot / denom
    }
}

#[async_trait]
impl tt_ports::repositories::vector_repository::VectorRepository for InMemoryCosineVectorRepo {
    async fn list_hashes(
        &self,
        scope: &tt_ports::repositories::vector_repository::VectorScope,
    ) -> Result<Vec<i64>, DomainError> {
        // Mirror `NamespacedRedbVectorRepository::list_hashes`, returning hashes across all
        // dimension partitions for `scope` without cross-dimension deduplication.
        let guard = self.records.lock().await;
        let Some(by_dim) = guard.get(&Self::scope_key(scope)) else {
            return Ok(Vec::new());
        };
        let mut hashes = Vec::new();
        for bucket in by_dim.values() {
            hashes.extend(bucket.keys().copied());
        }
        Ok(hashes)
    }

    async fn list_hashes_for_dimension(
        &self,
        scope: &tt_ports::repositories::vector_repository::VectorScope,
        dimension: usize,
    ) -> Result<Vec<i64>, DomainError> {
        let guard = self.records.lock().await;
        Ok(guard
            .get(&Self::scope_key(scope))
            .and_then(|by_dim| by_dim.get(&dimension))
            .map(|bucket| bucket.keys().copied().collect())
            .unwrap_or_default())
    }

    async fn upsert(
        &self,
        scope: &tt_ports::repositories::vector_repository::VectorScope,
        records: Vec<tt_ports::repositories::vector_repository::VectorRecord>,
    ) -> Result<(), DomainError> {
        let mut guard = self.records.lock().await;
        let by_dim = guard.entry(Self::scope_key(scope)).or_default();
        for rec in records {
            let dim = rec.embedding.len();
            by_dim
                .entry(dim)
                .or_default()
                .insert(rec.metadata.hash, rec);
        }
        Ok(())
    }

    async fn delete_hashes(
        &self,
        scope: &tt_ports::repositories::vector_repository::VectorScope,
        hashes: &[i64],
    ) -> Result<(), DomainError> {
        let mut guard = self.records.lock().await;
        if let Some(by_dim) = guard.get_mut(&Self::scope_key(scope)) {
            for bucket in by_dim.values_mut() {
                for h in hashes {
                    bucket.remove(h);
                }
            }
            by_dim.retain(|_, bucket| !bucket.is_empty());
        }
        Ok(())
    }

    async fn query(
        &self,
        scope: &tt_ports::repositories::vector_repository::VectorScope,
        embedding: Vec<f32>,
        limit: usize,
    ) -> Result<Vec<tt_ports::repositories::vector_repository::VectorMatch>, DomainError> {
        self.query_limits
            .lock()
            .await
            .push((scope.collection_id.clone(), limit));
        let guard = self.records.lock().await;
        let Some(bucket) = guard
            .get(&Self::scope_key(scope))
            .and_then(|by_dim| by_dim.get(&embedding.len()))
        else {
            return Ok(Vec::new());
        };
        let mut scored: Vec<tt_ports::repositories::vector_repository::VectorMatch> = bucket
            .values()
            .map(
                |rec| tt_ports::repositories::vector_repository::VectorMatch {
                    metadata: rec.metadata.clone(),
                    score: cosine_similarity(&embedding, &rec.embedding),
                },
            )
            .collect();
        scored.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.metadata.hash.cmp(&b.metadata.hash))
        });
        scored.truncate(limit);
        Ok(scored)
    }

    async fn purge_collection(&self, collection_id: &str) -> Result<(), DomainError> {
        let mut guard = self.records.lock().await;
        guard.retain(|(cid, _, _), _| cid != collection_id);
        Ok(())
    }

    async fn purge_all(&self) -> Result<(), DomainError> {
        self.records.lock().await.clear();
        Ok(())
    }
}

fn build_test_embedding_service(
    local_embed: Arc<dyn tt_ports::repositories::vector_repository::LocalEmbeddingRepository>,
) -> Arc<crate::services::embedding_service::EmbeddingService> {
    let ios_policy =
        resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
    Arc::new(crate::services::embedding_service::EmbeddingService::new(
        Arc::new(TestStubRemoteEmbedRepo),
        local_embed,
        Arc::new(TestSecretRepository::always("")),
        ios_policy,
    ))
}

#[tokio::test]
async fn unit_vector_recall_recalls_exact_tail_unit_of_long_unsectioned_and_sectioned_entries_without_smearing()
 {
    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{LocalEmbeddingModel, VectorRepository};

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());

    let embedder = Arc::new(ClosureLocalEmbedRepo::new(|_model, text, is_query| {
        if is_query {
            if text.contains("失落的观星校准装置") {
                return vec![0.0, 1.0, 0.0, 0.0];
            }
            if text.contains("破开古走廊的禁制") {
                return vec![0.0, 0.0, 1.0, 0.0];
            }
            if text.contains("温热回填校验") {
                return vec![0.0, 0.0, 0.0, 1.0];
            }
            return vec![1.0, 0.0, 0.0, 0.0];
        }
        if text.contains("UNSECTIONED_TAIL_FACT_901") {
            // Cosine 0.85 against query [0, 1, 0, 0]
            return vec![0.5268, 0.85, 0.0, 0.0];
        }
        if text.contains("SECTIONED_TAIL_FACT_902") {
            // Cosine 0.85 against query [0, 0, 1, 0]
            return vec![0.5268, 0.0, 0.85, 0.0];
        }
        if text.contains("WARM_BACKFILL_FACT_903") {
            return vec![0.5268, 0.0, 0.0, 0.85];
        }
        // Unrelated head/middle chunks: strictly orthogonal (cosine 0.0) to semantic queries.
        vec![1.0, 0.0, 0.0, 0.0]
    }));

    let embedding_service = build_test_embedding_service(embedder.clone());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "长卷密档";

    // Entry 1: >3,500-char unsectioned multi-paragraph entry with tail secret.
    let mut unsectioned_paras = Vec::new();
    for i in 1..=60 {
        unsectioned_paras.push(format!(
            "第{i:02}段码头货单流水记录：清晨运抵木箱、粗盐、麻绳与帆布补给，仓管员核对税票编号并加盖港口火漆章，确认货船准时停靠泊位后签字放行。"
        ));
    }
    unsectioned_paras.push(
        "最终补记：底部冷库暗门在潮退时开启，内藏星辉校准仪「UNSECTIONED_TAIL_FACT_901」，须持双环铜匙方可取走。"
            .to_string(),
    );
    let unsectioned_body = unsectioned_paras.join("\n\n");
    assert!(unsectioned_body.chars().count() > 3_500);

    // Entry 2: >3,500-char sectioned markdown entry with tail secret in chapter 5.
    let mut sectioned_parts = Vec::new();
    for ch in 1..=4 {
        let filler = format!(
            "第{ch}卷城防修缮细则：定期巡检城墙砖石缝隙与排水沟渠，记录石灰砂浆消耗量，确保雨季城门绞盘润滑顺畅且岗哨值守交替无误。"
        )
        .repeat(18);
        sectioned_parts.push(format!("## 第{ch}章 城墙维护记录\n{filler}"));
    }
    sectioned_parts.push(
        "## 第五章 终末密室机关\n琥珀沙漏倒转三次后可解除回廊封印「SECTIONED_TAIL_FACT_902」，但切勿在月食期间触碰青铜底座。"
            .to_string(),
    );
    let sectioned_body = sectioned_parts.join("\n\n");
    assert!(sectioned_body.chars().count() > 3_500);

    let e1 = make_entry(
        book,
        1,
        "旧港流水账",
        &["普通货单"],
        &unsectioned_body,
        false,
    );
    let e2 = make_entry(book, 2, "古堡修缮志", &["城防杂录"], &sectioned_body, false);
    wi_repo.put_book(book, 1, vec![e1, e2]).await;

    // 1. Indirect semantic query for unsectioned entry's tail unit (zero literal overlap!).
    let res1 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我们想打听如何找回失落的观星校准装置。".to_string(),
                token_budget: 4_000,
                auto_vector_index_enabled: true,
                local_embedding_model: LocalEmbeddingModel::Qwen3Embedding06B,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("unsectioned tail vector recall succeeds");

    let e1_units = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap();
    assert!(
        e1_units.len() >= 3,
        "3,500+ char unsectioned entry must split into multiple units, got {}",
        e1_units.len()
    );
    let e1_head_id = e1_units.first().unwrap().unit_id.clone();
    let e1_tail_id = e1_units.last().unwrap().unit_id.clone();
    assert_eq!(
        res1.trace.unit_vector_hits_count, 1,
        "only the exact tail unit should hit unit_vector_hits"
    );
    assert!(
        res1.brief.text.contains("UNSECTIONED_TAIL_FACT_901"),
        "expected unsectioned tail fact in <scene_brief>:\n{}",
        res1.brief.text
    );
    assert_eq!(
        res1.brief.included_unit_ids.first().map(String::as_str),
        Some(e1_tail_id.as_str()),
        "exact tail unit must rank #1 in included_unit_ids: {:?}",
        res1.brief.included_unit_ids
    );
    for mid in &e1_units[1..e1_units.len() - 1] {
        assert!(
            !res1.brief.included_unit_ids.contains(&mid.unit_id),
            "unrelated middle unit {} must NOT be smeared with tail vector hit: {:?}",
            mid.unit_id,
            res1.brief.included_unit_ids
        );
    }
    if res1.brief.included_unit_ids.contains(&e1_head_id) {
        assert!(
            res1.trace.ppr_promoted_units.contains(&e1_head_id),
            "head unit may only appear via secondary PPR graph link, never via smeared vector hit: ppr={:?} included={:?}",
            res1.trace.ppr_promoted_units,
            res1.brief.included_unit_ids
        );
    }

    // 2. Indirect semantic query for sectioned entry's tail unit (zero literal overlap!).
    let res2 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "请问怎样破开古走廊的禁制？".to_string(),
                token_budget: 4_000,
                auto_vector_index_enabled: true,
                local_embedding_model: LocalEmbeddingModel::Qwen3Embedding06B,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("sectioned tail vector recall succeeds");

    let e2_units = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 2)])
        .await
        .unwrap();
    assert!(
        e2_units.len() >= 5,
        "3,500+ char sectioned entry must split into >=5 units, got {}",
        e2_units.len()
    );
    let e2_head_id = e2_units.first().unwrap().unit_id.clone();
    let e2_tail_id = e2_units.last().unwrap().unit_id.clone();
    assert_eq!(res2.trace.unit_vector_hits_count, 1);
    assert!(
        res2.brief.text.contains("SECTIONED_TAIL_FACT_902"),
        "expected sectioned tail fact in <scene_brief>:\n{}",
        res2.brief.text
    );
    assert_eq!(
        res2.brief.included_unit_ids.first().map(String::as_str),
        Some(e2_tail_id.as_str()),
        "exact chapter-5 tail unit must rank #1 in included_unit_ids: {:?}",
        res2.brief.included_unit_ids
    );
    for mid in &e2_units[1..e2_units.len() - 1] {
        assert!(
            !res2.brief.included_unit_ids.contains(&mid.unit_id),
            "unrelated chapter unit {} must NOT be smeared with chapter-5 tail hit: {:?}",
            mid.unit_id,
            res2.brief.included_unit_ids
        );
    }
    if res2.brief.included_unit_ids.contains(&e2_head_id) {
        assert!(
            res2.trace.ppr_promoted_units.contains(&e2_head_id),
            "chapter-1 head unit may only appear via secondary PPR graph link, never via smeared vector hit: ppr={:?} included={:?}",
            res2.trace.ppr_promoted_units,
            res2.brief.included_unit_ids
        );
    }

    // 3. Step 0 warm backfill: pre-compile a second book with `sync_unit_vectors: false`
    //    (IR is warm, `wi_units:{book}` is empty), then run `plan_world_context` with
    //    `auto_vector_index_enabled: true` -> Step 0 lazily backfills unit vectors!
    let warm_book = "温热回填书";
    let e3 = make_entry(
        warm_book,
        10,
        "秘银档案",
        &["冷门词"],
        "寒霜塔顶封存着星象仪图纸「WARM_BACKFILL_FACT_903」。",
        false,
    );
    wi_repo.put_book(warm_book, 1, vec![e3]).await;
    service
        .compile_books(
            &[warm_book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("IR-only compile succeeds");

    let warm_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::Qwen3Embedding06B)
        .scope(&unit_vector_collection_id(warm_book));
    assert!(
        vector_repo
            .list_hashes(&warm_scope)
            .await
            .unwrap()
            .is_empty(),
        "precondition: unit vector scope must be empty before Step 0 backfill"
    );

    let res3 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, warm_book.to_string())],
                user_input: "进行温热回填校验测试。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                local_embedding_model: LocalEmbeddingModel::Qwen3Embedding06B,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("warm Step 0 backfill succeeds");

    assert!(
        !vector_repo
            .list_hashes(&warm_scope)
            .await
            .unwrap()
            .is_empty(),
        "Step 0 must automatically backfill missing unit vectors on IR-warm books"
    );
    assert!(
        res3.brief.text.contains("WARM_BACKFILL_FACT_903"),
        "expected backfilled unit recalled in <scene_brief>:\n{}",
        res3.brief.text
    );
}

#[tokio::test]
async fn unit_vector_stepped_post_filter_expansion_recovers_rank_33_past_32_zero_probability_distractors()
 {
    use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());

    let embedder = Arc::new(ClosureLocalEmbedRepo::new(|_model, text, is_query| {
        if is_query {
            return vec![1.0, 0.0];
        }
        if text.contains("DISTRACTOR_PROB_ZERO") {
            // Cosine ~0.99 against query [1.0, 0.0]
            return vec![0.99, 0.141_067_36];
        }
        if text.contains("RANK_33_VALID_RECOVERED") {
            // Cosine 0.78 against query [1.0, 0.0]
            return vec![0.78, 0.625_779_5];
        }
        vec![0.0, 1.0]
    }));

    let embedding_service = build_test_embedding_service(embedder);
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "阶梯扩容测试书";
    let mut entries = Vec::with_capacity(33);
    for uid in 1..=32_i64 {
        let mut distractor = make_entry(
            book,
            uid,
            &format!("零概率干扰项#{uid}"),
            &[&format!("干扰词{uid}")],
            &format!("零概率屏蔽内容「DISTRACTOR_PROB_ZERO_{uid}」，绝不应进入最终上下文。"),
            false,
        );
        distractor.use_probability = true;
        distractor.probability = 0;
        refresh_entry_derived_fields(&mut distractor, false);
        entries.push(distractor);
    }
    let valid_rank_33 = make_entry(
        book,
        33,
        "青铜地砖秘录",
        &["冷门秘钥"],
        "星盘观测台的青铜地砖下埋藏着真品星图「RANK_33_VALID_RECOVERED」。",
        false,
    );
    entries.push(valid_rank_33);
    wi_repo.put_book(book, 1, entries).await;

    let res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "寻找隐秘星图室的下落。".to_string(),
                token_budget: 4_000,
                auto_vector_index_enabled: true,
                local_embedding_model: LocalEmbeddingModel::Qwen3Embedding06B,
                vector_top_k: 32,
                vector_min_score: 0.35,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("stepped expansion recall succeeds");

    let query_limits: Vec<usize> = vector_repo
        .recorded_query_limits()
        .await
        .into_iter()
        .map(|(_, limit)| limit)
        .collect();
    assert_eq!(
        query_limits,
        vec![32, 96],
        "must expand from base_top_k=32 to 96 and stop once collection is exhausted"
    );
    assert_eq!(res.trace.unit_vector_hits_count, 1);
    assert!(
        res.trace.diagnostics.iter().any(|d| {
            d.contains("vector: stepped_expansion[阶梯扩容测试书]")
                && d.contains("final_limit=96")
                && d.contains("valid=1")
                && d.contains("filtered_ineligible=32")
                && d.contains("stale=0")
        }),
        "expected stepped expansion diagnostic, got: {:?}",
        res.trace.diagnostics
    );
    assert!(
        res.brief.text.contains("RANK_33_VALID_RECOVERED"),
        "rank-33 valid unit must be recovered via stepped expansion:\n{}",
        res.brief.text
    );
    assert!(
        !res.brief.text.contains("DISTRACTOR_PROB_ZERO"),
        "probability=0 distractors must never leak into <scene_brief>:\n{}",
        res.brief.text
    );
}

#[tokio::test]
async fn unit_vector_comment_and_keys_edit_invalidates_stale_vectors_and_rejects_stale_hashes() {
    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{LocalEmbeddingModel, VectorRepository};

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());

    let embedder = Arc::new(ClosureLocalEmbedRepo::new(|_model, text, is_query| {
        if is_query || text.contains("META_EDIT_FACT_303") {
            vec![1.0, 0.0]
        } else {
            vec![0.0, 1.0]
        }
    }));

    let embedding_service = build_test_embedding_service(embedder);
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "元数据失效书";
    let original = make_entry(
        book,
        1,
        "旧标题",
        &["旧钥匙"],
        "藏宝阁北墙刻着星月暗纹「META_EDIT_FACT_303」。",
        false,
    );
    let body_sha = original.content_sha256.clone();
    wi_repo.put_book(book, 1, vec![original.clone()]).await;

    // 1. Initial turn compiles IR and indexes unit vector hash H1.
    //    Query has zero literal lexical overlap with the entry so ONLY dense vector recall triggers.
    let initial = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "请问密室北壁上的古老符号指向何方？".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                local_embedding_model: LocalEmbeddingModel::Qwen3Embedding06B,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("initial recall succeeds");
    assert_eq!(initial.trace.unit_vector_hits_count, 1);
    assert!(initial.brief.text.contains("META_EDIT_FACT_303"));

    let scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::Qwen3Embedding06B)
        .scope(&unit_vector_collection_id(book));
    let hashes_v1 = vector_repo.list_hashes(&scope).await.unwrap();
    assert_eq!(hashes_v1.len(), 1);
    let hash_v1 = hashes_v1[0];

    // 2. Edit comment & keys WITHOUT changing body (`content_sha256` identical!).
    let mut edited = original;
    edited.comment = "新标题".to_string();
    edited.keys = vec!["新钥匙".to_string()];
    refresh_entry_derived_fields(&mut edited, false);
    assert_eq!(
        edited.content_sha256, body_sha,
        "precondition: content_sha256 must stay identical on comment/keys-only edit"
    );

    // 2A. Simulate stale un-synced vector store (preloaded edited header, auto sync disabled,
    //     no revision bump): online recall MUST reject stale hash H1 cleanly.
    let edited_header = WorldEntryHeader::from_entry(&edited);
    let stale_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "请问密室北壁上的古老符号指向何方？".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: false,
                preloaded_headers: Some(Arc::new(vec![edited_header])),
                local_embedding_model: LocalEmbeddingModel::Qwen3Embedding06B,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("stale hash check succeeds");
    assert_eq!(
        stale_res.trace.unit_vector_hits_count, 0,
        "stale unit vector after comment/keys edit must be rejected online"
    );
    assert!(
        stale_res
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("vector: discarded 1 stale vector hit(s) (content hash mismatch)")),
        "expected stale vector hash diagnostic, got: {:?}",
        stale_res.trace.diagnostics
    );
    assert!(!stale_res.brief.text.contains("META_EDIT_FACT_303"));

    // 2B. Persist edited entry with bumped revision -> Step 0 invalidates H1 and indexes H2.
    wi_repo.put_book(book, 2, vec![edited]).await;
    let refreshed = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "请问密室北壁上的古老符号指向何方？".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                local_embedding_model: LocalEmbeddingModel::Qwen3Embedding06B,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("refreshed recall succeeds");

    let hashes_v2 = vector_repo.list_hashes(&scope).await.unwrap();
    assert_eq!(hashes_v2.len(), 1);
    assert_ne!(
        hashes_v2[0], hash_v1,
        "comment/keys edit must replace old unit vector hash with a new hash"
    );
    assert_eq!(refreshed.trace.unit_vector_hits_count, 1);
    assert!(
        !refreshed
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("discarded")),
        "freshly synced unit vectors must have zero stale discards: {:?}",
        refreshed.trace.diagnostics
    );
    assert!(refreshed.brief.text.contains("META_EDIT_FACT_303"));
}

#[tokio::test]
async fn unit_vector_model_config_isolation_separates_harrier_from_qwen3() {
    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{LocalEmbeddingModel, VectorRepository};

    let wi_repo = Arc::new(InMemoryWorldInfoRepo::default());
    let compiler_repo = Arc::new(InMemoryWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());

    let embedder = Arc::new(ClosureLocalEmbedRepo::new(|model, text, is_query| {
        if is_query {
            return match model {
                LocalEmbeddingModel::HarrierOss270M => vec![1.0, 0.0, 0.0],
                LocalEmbeddingModel::Qwen3Embedding06B => vec![0.0, 1.0, 0.0],
                LocalEmbeddingModel::BekkoA8M => vec![0.0, 0.0, 1.0],
            };
        }
        if text.contains("HARRIER_ONLY_FACT_401") {
            return match model {
                LocalEmbeddingModel::HarrierOss270M => vec![0.86, 0.0, 0.510_294],
                _ => vec![0.0, 0.0, 1.0],
            };
        }
        if text.contains("QWEN_ONLY_FACT_402") {
            return match model {
                LocalEmbeddingModel::Qwen3Embedding06B => vec![0.0, 0.86, 0.510_294],
                _ => vec![0.0, 0.0, 1.0],
            };
        }
        vec![0.0, 0.0, 1.0]
    }));

    let embedding_service = build_test_embedding_service(embedder.clone());
    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "模型隔离书";
    let e1 = make_entry(
        book,
        1,
        "北境钟楼密档",
        &["冷门标签甲"],
        "寒雾钟楼下藏有哈里尔专属情报「HARRIER_ONLY_FACT_401」。",
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "南港栈桥密档",
        &["冷门标签乙"],
        "潮汐栈桥下藏有千问专属情报「QWEN_ONLY_FACT_402」。",
        false,
    );
    wi_repo.put_book(book, 1, vec![e1, e2]).await;

    // 1. Index & query under HarrierOss270M: Qwen3 scope must remain empty!
    //    Query has zero literal lexical overlap with either entry.
    let harrier_res = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "请告知今夜会面的暗语是什么？".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                local_embedding_model: LocalEmbeddingModel::HarrierOss270M,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Harrier recall succeeds");

    let harrier_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::HarrierOss270M)
        .scope(&unit_vector_collection_id(book));
    let qwen_scope = EmbeddingSourceContext::local_default(LocalEmbeddingModel::Qwen3Embedding06B)
        .scope(&unit_vector_collection_id(book));

    assert_eq!(
        vector_repo.list_hashes(&harrier_scope).await.unwrap().len(),
        2
    );
    assert!(
        vector_repo
            .list_hashes(&qwen_scope)
            .await
            .unwrap()
            .is_empty(),
        "indexing under HarrierOss270M must never write to Qwen3Embedding06B scope"
    );
    assert!(harrier_res.brief.text.contains("HARRIER_ONLY_FACT_401"));
    assert!(!harrier_res.brief.text.contains("QWEN_ONLY_FACT_402"));

    // 2. Also populate Qwen3Embedding06B scope in the same repo.
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: true,
                local_embedding_model: LocalEmbeddingModel::Qwen3Embedding06B,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Qwen3 sync succeeds");
    assert_eq!(vector_repo.list_hashes(&qwen_scope).await.unwrap().len(), 2);

    // 3. Re-query under HarrierOss270M: must retrieve ONLY Harrier vectors and never leak Qwen3!
    let _ = embedder.take_recorded_models();
    let harrier_res_2 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "请告知今夜会面的暗语是什么？".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                local_embedding_model: LocalEmbeddingModel::HarrierOss270M,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("isolated Harrier recall succeeds");

    let recorded = embedder.take_recorded_models();
    assert_eq!(
        recorded,
        vec![(LocalEmbeddingModel::HarrierOss270M, true)],
        "warm Harrier turn must invoke only a single Harrier query embed (zero Qwen3 calls)"
    );
    assert!(harrier_res_2.brief.text.contains("HARRIER_ONLY_FACT_401"));
    assert!(
        !harrier_res_2.brief.text.contains("QWEN_ONLY_FACT_402"),
        "Harrier query must never leak Qwen3 vectors:\n{}",
        harrier_res_2.brief.text
    );
}

#[tokio::test]
async fn unit_vector_partial_sync_failure_recovers_missing_delta_without_book_edits_and_restores_warm_noop()
 {
    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorRepository,
    };

    struct PartialFailEmbedder {
        doc_call_count: AtomicUsize,
        fail_doc_call_index: AtomicUsize,
        doc_batch_sizes: std::sync::Mutex<Vec<usize>>,
        query_call_count: AtomicUsize,
    }

    impl PartialFailEmbedder {
        fn new(fail_doc_call_index: usize) -> Self {
            Self {
                doc_call_count: AtomicUsize::new(0),
                fail_doc_call_index: AtomicUsize::new(fail_doc_call_index),
                doc_batch_sizes: std::sync::Mutex::new(Vec::new()),
                query_call_count: AtomicUsize::new(0),
            }
        }

        fn reset_metrics(&self) {
            self.doc_batch_sizes.lock().unwrap().clear();
            self.query_call_count.store(0, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for PartialFailEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if req.is_query {
                self.query_call_count.fetch_add(1, Ordering::SeqCst);
                return Ok(req.texts.iter().map(|_| vec![0.0, 1.0, 0.0, 0.0]).collect());
            }
            let call_idx = self.doc_call_count.fetch_add(1, Ordering::SeqCst) + 1;
            let target_fail = self.fail_doc_call_index.load(Ordering::SeqCst);
            if target_fail > 0 && call_idx == target_fail {
                return Err(DomainError::InternalError(
                    "transient batch-2 embedding error".to_string(),
                ));
            }
            self.doc_batch_sizes.lock().unwrap().push(req.texts.len());
            Ok(req
                .texts
                .iter()
                .map(|text| {
                    if text.contains("BATCH2_TARGET_FACT_35") {
                        vec![0.435_89, 0.90, 0.0, 0.0]
                    } else {
                        vec![1.0, 0.0, 0.0, 0.0]
                    }
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());
    let embedder = Arc::new(PartialFailEmbedder::new(2));
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "分批容错自愈大书";
    let mut entries = Vec::with_capacity(36);
    for uid in 1..=36_i64 {
        let body = if uid == 35 {
            "海底星象仪密室封存着失落星核「BATCH2_TARGET_FACT_35」，仅于潮汐低谷显现。".to_string()
        } else {
            format!("第 {uid:02} 号港务巡逻简报：常规换防与油灯维护记录。")
        };
        entries.push(make_entry(
            book,
            uid,
            &format!("港务卷宗#{uid:02}"),
            &[&format!("冷门编号{uid:02}")],
            &body,
            false,
        ));
    }
    wi_repo.inner.put_book(book, 1, entries).await;

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    // Turn 1: batch 1 (32 units) succeeds, batch 2 (4 units, including uid=35) fails!
    // Must degrade gracefully without crashing, leaving 32 hashes (non-empty) in `wi_units:{book}`.
    let turn1 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我们想调查深海古老遗物的下落。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Turn 1 must degrade gracefully on batch-2 embed error");

    assert_eq!(vector_repo.list_hashes(&scope).await.unwrap().len(), 32);
    assert!(
        turn1
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains(&format!("unit_vector_sync_degraded[{book}]"))),
        "expected graceful degradation diagnostic on Turn 1, got: {:?}",
        turn1.trace.diagnostics
    );
    assert!(
        !turn1.brief.text.contains("BATCH2_TARGET_FACT_35"),
        "unindexed batch-2 unit must not be recalled before recovery"
    );

    // Flip embedder back to healthy WITHOUT modifying the worldbook!
    embedder.fail_doc_call_index.store(0, Ordering::SeqCst);
    embedder.reset_metrics();
    wi_repo.reset_counts();
    compiler_repo.reset_counts();

    // Turn 2: automatically backfills ONLY the 4 missing units (NOT re-embedding the 32!)
    // and recalls uid=35 via unit-level dense vector search in the same turn.
    let turn2 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我们想调查深海古老遗物的下落。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Turn 2 delta recovery succeeds");

    assert_eq!(
        *embedder.doc_batch_sizes.lock().unwrap(),
        vec![4],
        "Turn 2 must embed ONLY the 4 missing units from batch 2"
    );
    let mut fetched_uids: Vec<i64> = wi_repo
        .fetched_entry_keys
        .lock()
        .await
        .iter()
        .map(|(_, uid)| *uid)
        .collect();
    fetched_uids.sort_unstable();
    assert_eq!(
        fetched_uids,
        vec![33, 34, 35, 36],
        "Turn 2 must load entry bodies ONLY for the 4 missing batch-2 entries"
    );
    assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
    assert_eq!(vector_repo.list_hashes(&scope).await.unwrap().len(), 36);
    assert_eq!(turn2.trace.unit_vector_hits_count, 1);
    assert!(
        turn2.brief.text.contains("BATCH2_TARGET_FACT_35"),
        "Turn 2 must recall the backfilled batch-2 unit:\n{}",
        turn2.brief.text
    );

    // Turn 3: now 100% synced -> strictly ZERO entry body reads, ZERO full unit scans,
    // and ZERO document embed calls (only the single online query embed)!
    embedder.reset_metrics();
    wi_repo.reset_counts();
    compiler_repo.reset_counts();

    let turn3 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我们想调查深海古老遗物的下落。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Turn 3 warm no-op succeeds");

    assert!(
        embedder.doc_batch_sizes.lock().unwrap().is_empty(),
        "Turn 3 warm no-op must perform ZERO document embed calls"
    );
    assert_eq!(embedder.query_call_count.load(Ordering::SeqCst), 1);
    assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
    assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        compiler_repo
            .list_compiled_units_calls
            .load(Ordering::SeqCst),
        0
    );
    assert_eq!(turn3.trace.unit_vector_hits_count, 1);
    assert!(turn3.brief.text.contains("BATCH2_TARGET_FACT_35"));
}

#[tokio::test]
async fn unit_vector_recovers_after_auto_sync_disabled_edits_and_round_trip_model_switch() {
    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorRepository,
    };

    struct TrackingModelEmbedder {
        doc_batches: std::sync::Mutex<Vec<(LocalEmbeddingModel, usize)>>,
    }

    impl TrackingModelEmbedder {
        fn new() -> Self {
            Self {
                doc_batches: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn take_doc_batches(&self) -> Vec<(LocalEmbeddingModel, usize)> {
            std::mem::take(&mut *self.doc_batches.lock().unwrap())
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for TrackingModelEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if req.is_query {
                return Ok(req
                    .texts
                    .iter()
                    .map(|text| {
                        if text.contains("询问修缮后的灯塔密码") {
                            vec![0.0, 1.0, 0.0, 0.0]
                        } else {
                            vec![0.0, 0.0, 1.0, 0.0]
                        }
                    })
                    .collect());
            }
            self.doc_batches
                .lock()
                .unwrap()
                .push((req.model, req.texts.len()));
            Ok(req
                .texts
                .iter()
                .map(|text| {
                    if text.contains("EDITED_LIGHTHOUSE_SECRET_V2") {
                        vec![0.435_89, 0.90, 0.0, 0.0]
                    } else if text.contains("MODEL_ROUNDTRIP_SECRET_V3") {
                        vec![0.435_89, 0.0, 0.90, 0.0]
                    } else {
                        vec![1.0, 0.0, 0.0, 0.0]
                    }
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());
    let embedder = Arc::new(TrackingModelEmbedder::new());
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "关闭同步与模型往返书";
    let mut entries = vec![
        make_entry(
            book,
            1,
            "海港常态志",
            &["冷门甲"],
            "常规潮汐水位记录。",
            false,
        ),
        make_entry(
            book,
            2,
            "旧灯塔笔记",
            &["冷门乙"],
            "旧版灯塔燃料清单。",
            false,
        ),
        make_entry(
            book,
            3,
            "旧钟楼笔记",
            &["冷门丙"],
            "旧版钟楼齿轮记录。",
            false,
        ),
    ];
    wi_repo.inner.put_book(book, 1, entries.clone()).await;

    let qwen = LocalEmbeddingModel::Qwen3Embedding06B;
    let harrier = LocalEmbeddingModel::HarrierOss270M;
    let qwen_scope =
        EmbeddingSourceContext::local_default(qwen).scope(&unit_vector_collection_id(book));

    // 1. Initial turn under Qwen3 with `auto_vector_index_enabled = true`.
    service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "询问修缮后的灯塔密码。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: qwen,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("initial Qwen3 turn succeeds");
    assert_eq!(embedder.take_doc_batches(), vec![(qwen, 3)]);

    // 2. Edit entry #2 while `auto_vector_index_enabled = false` -> IR compiles to rev=2,
    //    but `wi_units:{book}` remains non-empty with old stale hash for uid=2.
    entries[1].content = "新灯塔核心口令为「EDITED_LIGHTHOUSE_SECRET_V2」。".to_string();
    refresh_entry_derived_fields(&mut entries[1], false);
    wi_repo.inner.put_book(book, 2, entries.clone()).await;

    service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "询问修缮后的灯塔密码。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: false,
                enable_atomic_closure: false,
                local_embedding_model: qwen,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("auto-sync-disabled turn succeeds");
    assert!(embedder.take_doc_batches().is_empty());

    // 3. Re-enable `auto_vector_index_enabled = true` WITHOUT touching the worldbook again ->
    //    Step 0 detects cache miss, deletes old hash for uid=2, embeds ONLY uid=2 (1 doc!).
    wi_repo.reset_counts();
    let recovered = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "询问修缮后的灯塔密码。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: qwen,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("re-enabled auto-sync recovery succeeds");

    assert_eq!(embedder.take_doc_batches(), vec![(qwen, 1)]);
    assert_eq!(vector_repo.list_hashes(&qwen_scope).await.unwrap().len(), 3);
    assert_eq!(recovered.trace.unit_vector_hits_count, 1);
    assert!(
        recovered.brief.text.contains("EDITED_LIGHTHOUSE_SECRET_V2"),
        "re-enabled auto-sync must recover edited unit without further book edits:\n{}",
        recovered.brief.text
    );

    // 4. Round-trip model switch: edit entry #3 (`rev=3`), run under Model B (Harrier),
    //    then switch back to Model A (Qwen3) WITHOUT modifying the book!
    entries[2].content = "新钟楼暗格藏有密匙「MODEL_ROUNDTRIP_SECRET_V3」。".to_string();
    refresh_entry_derived_fields(&mut entries[2], false);
    wi_repo.inner.put_book(book, 3, entries).await;

    service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "打听钟楼暗格里的物品。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: harrier,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Harrier edit turn succeeds");
    assert_eq!(embedder.take_doc_batches(), vec![(harrier, 3)]);

    // Switch back to Qwen3 without editing the worldbook: must delete stale uid=3 hash
    // in Qwen3 scope, embed ONLY uid=3 (1 doc!), and recall `MODEL_ROUNDTRIP_SECRET_V3`!
    let roundtrip = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "打听钟楼暗格里的物品。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: qwen,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Qwen3 round-trip recovery succeeds");

    assert_eq!(embedder.take_doc_batches(), vec![(qwen, 1)]);
    assert_eq!(roundtrip.trace.unit_vector_hits_count, 1);
    assert!(
        roundtrip.brief.text.contains("MODEL_ROUNDTRIP_SECRET_V3"),
        "round-trip model switch back to Qwen3 must repair edited unit:\n{}",
        roundtrip.brief.text
    );
}

#[tokio::test]
async fn unit_vector_same_model_dimension_switch_self_heals_unchanged_book_and_falls_back_when_auto_sync_off()
 {
    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use crate::services::world_info_engine_service::entry_vector_hash;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorMetadata,
        VectorRecord, VectorRepository,
    };

    struct SwitchableDimensionEmbedder {
        dimension: AtomicUsize,
        doc_embed_calls: AtomicUsize,
        query_embed_calls: AtomicUsize,
    }

    impl SwitchableDimensionEmbedder {
        fn new(dimension: usize) -> Self {
            Self {
                dimension: AtomicUsize::new(dimension),
                doc_embed_calls: AtomicUsize::new(0),
                query_embed_calls: AtomicUsize::new(0),
            }
        }

        fn reset_counts(&self) {
            self.doc_embed_calls.store(0, Ordering::SeqCst);
            self.query_embed_calls.store(0, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for SwitchableDimensionEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            let dim = self.dimension.load(Ordering::SeqCst);
            if req.is_query {
                self.query_embed_calls.fetch_add(1, Ordering::SeqCst);
                let mut q = vec![0.0_f32; dim];
                q[1] = 1.0;
                return Ok(vec![q; req.texts.len()]);
            }
            self.doc_embed_calls.fetch_add(1, Ordering::SeqCst);
            Ok(req
                .texts
                .iter()
                .map(|text| {
                    let mut v = vec![0.0_f32; dim];
                    if text.contains("DIM_SWITCH_SECRET_808") {
                        v[0] = 0.435_89;
                        v[1] = 0.90;
                    } else {
                        v[0] = 1.0;
                    }
                    v
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());
    let embedder = Arc::new(SwitchableDimensionEmbedder::new(4));
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "同模型维度切换自愈书";
    let e1 = make_entry(
        book,
        1,
        "星港常规值守录",
        &["冷门词甲"],
        "星港东码头日常货轮装卸登记。",
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "星港底舱秘闻",
        &["冷门词乙"],
        "沉没星舰的密钥舱藏有校准核心「DIM_SWITCH_SECRET_808」。",
        false,
    );
    let e2_sha = e2.content_sha256.clone();
    wi_repo.inner.put_book(book, 1, vec![e1, e2]).await;

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let unit_scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    // 1. Initial turn at `dim = 4`: indexes both units in `dim = 4` and recalls e2.
    let turn1 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "打听沉船深处的古老核心装置。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("initial dim=4 turn succeeds");
    assert_eq!(
        vector_repo
            .list_hashes_for_dimension(&unit_scope, 4)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(turn1.trace.unit_vector_hits_count, 1);
    assert!(turn1.brief.text.contains("DIM_SWITCH_SECRET_808"));

    // 2. Switch embedder to `dim = 8` under the SAME `LocalEmbeddingModel` WITHOUT editing
    //    entry content, comment, keys, or book revision!
    embedder.dimension.store(8, Ordering::SeqCst);
    embedder.reset_counts();
    wi_repo.reset_counts();
    compiler_repo.reset_counts();

    let turn2 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "打听沉船深处的古老核心装置。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("dim=8 online self-heal turn succeeds");

    assert_eq!(
        vector_repo
            .list_hashes_for_dimension(&unit_scope, 8)
            .await
            .unwrap()
            .len(),
        2,
        "online self-heal must populate all units in the new dim=8 partition"
    );
    assert_eq!(embedder.query_embed_calls.load(Ordering::SeqCst), 1);
    assert_eq!(embedder.doc_embed_calls.load(Ordering::SeqCst), 1);
    assert!(
        turn2.trace.diagnostics.iter().any(|d| d.contains(&format!(
            "vector: dimension_mismatch_self_heal[{book}] query_dim=8"
        ))),
        "expected dimension mismatch self-heal diagnostic, got: {:?}",
        turn2.trace.diagnostics
    );
    assert_eq!(turn2.trace.unit_vector_hits_count, 1);
    assert!(
        turn2.brief.text.contains("DIM_SWITCH_SECRET_808"),
        "dim=8 self-heal must recall the matched unit in the SAME turn:\n{}",
        turn2.brief.text
    );

    // 3. Subsequent turn at `dim = 8`: Warm No-Op restored -> 0 document embeds, 0 body reads!
    embedder.reset_counts();
    wi_repo.reset_counts();
    compiler_repo.reset_counts();

    let turn3 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "打听沉船深处的古老核心装置。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("warm dim=8 turn succeeds");

    assert_eq!(embedder.query_embed_calls.load(Ordering::SeqCst), 1);
    assert_eq!(embedder.doc_embed_calls.load(Ordering::SeqCst), 0);
    assert_eq!(wi_repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 0);
    assert_eq!(wi_repo.list_entries_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        compiler_repo
            .list_compiled_units_calls
            .load(Ordering::SeqCst),
        0
    );
    assert_eq!(turn3.trace.unit_vector_hits_count, 1);
    assert!(turn3.brief.text.contains("DIM_SWITCH_SECRET_808"));

    // 4. Switch to `dim = 12` with `auto_vector_index_enabled = false`, seeding legacy `wi:{book}`
    //    at `dim = 12`: must NOT re-embed documents, must log `dimension_partition_empty`, and
    //    must cleanly fall back to `wi:{book}`!
    let legacy_entry_scope =
        EmbeddingSourceContext::local_default(model).scope(&format!("wi:{book}"));
    let mut legacy_vec = vec![0.0_f32; 12];
    legacy_vec[0] = 0.435_89;
    legacy_vec[1] = 0.90;
    vector_repo
        .upsert(
            &legacy_entry_scope,
            vec![VectorRecord {
                metadata: VectorMetadata {
                    hash: entry_vector_hash(2, &e2_sha),
                    text: "2".to_string(),
                    index: 2,
                },
                embedding: legacy_vec,
            }],
        )
        .await
        .unwrap();

    embedder.dimension.store(12, Ordering::SeqCst);
    embedder.reset_counts();

    let turn4 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "打听沉船深处的古老核心装置。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: false,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("dim=12 entry-level fallback turn succeeds");

    assert_eq!(embedder.query_embed_calls.load(Ordering::SeqCst), 1);
    assert_eq!(embedder.doc_embed_calls.load(Ordering::SeqCst), 0);
    assert!(
        turn4.trace.diagnostics.iter().any(|d| d.contains(&format!(
            "vector: dimension_partition_empty[{book}] query_dim=12; checking entry-level fallback"
        ))),
        "expected empty dimension partition fallback diagnostic, got: {:?}",
        turn4.trace.diagnostics
    );
    assert!(
        turn4.brief.text.contains("DIM_SWITCH_SECRET_808"),
        "must fall back to legacy `wi:{{book}}` entry-level vectors when auto-sync is off:\n{}",
        turn4.brief.text
    );
}

#[tokio::test]
async fn background_unit_vector_sync_does_not_block_chat_turn_and_completes_for_next_turn() {
    use std::time::{Duration, Instant};
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest,
    };

    struct SlowBatchEmbedder {
        batch_delay: Duration,
        doc_batch_calls: AtomicUsize,
        query_calls: AtomicUsize,
    }

    impl SlowBatchEmbedder {
        fn new(batch_delay: Duration) -> Self {
            Self {
                batch_delay,
                doc_batch_calls: AtomicUsize::new(0),
                query_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for SlowBatchEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if req.is_query {
                self.query_calls.fetch_add(1, Ordering::SeqCst);
                return Ok(vec![vec![0.0, 1.0, 0.0, 0.0]; req.texts.len()]);
            }
            self.doc_batch_calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.batch_delay).await;
            Ok(req
                .texts
                .iter()
                .map(|text| {
                    if text.contains("TAIL_BG_VECTOR_FACT_909") {
                        vec![0.435_89, 0.90, 0.0, 0.0]
                    } else {
                        vec![1.0, 0.0, 0.0, 0.0]
                    }
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());
    let embedder = Arc::new(SlowBatchEmbedder::new(Duration::from_millis(250)));
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "后台向量非阻塞书";
    let entries = vec![
        make_entry(
            book,
            1,
            "常规港口值班日志",
            &["冷门词甲"],
            "东码头每日船只进出登记。",
            false,
        ),
        make_entry(
            book,
            2,
            "穹顶残卷",
            &["冷门词乙"],
            "赤铜机关匣封存的口令是「TAIL_BG_VECTOR_FACT_909」。",
            false,
        ),
    ];
    wi_repo.inner.put_book(book, 1, entries).await;

    let model = LocalEmbeddingModel::Qwen3Embedding06B;

    // Turn 1: live chat hot path (`sync_unit_vectors_inline: false`) must NOT wait for the
    // 250ms embedder batch — completes quickly, enqueues background sync, and returns a valid plan.
    let turn1_start = Instant::now();
    let turn1 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "打听圣殿地窖里的神秘暗语。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                sync_unit_vectors_inline: false,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Turn 1 non-blocking plan succeeds");
    let turn1_elapsed = turn1_start.elapsed();
    assert!(
        turn1_elapsed < Duration::from_millis(150),
        "Turn 1 must not block on 250ms background embedder; elapsed={turn1_elapsed:?}"
    );
    assert_eq!(
        turn1.trace.background_vector_sync_queued,
        vec![book.to_string()]
    );
    assert!(
        turn1
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains(&format!("vector: background_sync_queued=[{book}]"))),
        "expected background_sync_queued diagnostic, got: {:?}",
        turn1.trace.diagnostics
    );
    assert!(
        service.has_in_flight_unit_vector_syncs(),
        "background sync task should still be in flight right after Turn 1"
    );

    // Yield briefly so the background task enters its 250ms embedder sleep, then issue Turn 1b
    // concurrently: must remain non-blocking and deduplicated (zero duplicate embed batches!).
    tokio::time::sleep(Duration::from_millis(20)).await;
    let turn1b_start = Instant::now();
    let turn1b = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "打听圣殿地窖里的神秘暗语。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                sync_unit_vectors_inline: false,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("concurrent Turn 1b plan succeeds");
    assert!(
        turn1b_start.elapsed() < Duration::from_millis(150),
        "Turn 1b must not block while background sync is in flight"
    );
    assert!(
        turn1b.trace.background_vector_sync_queued.is_empty(),
        "in-flight book must be deduplicated without re-queueing: {:?}",
        turn1b.trace.background_vector_sync_queued
    );

    // Wait (up to 2s) for the single background sync task to finish.
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while service.has_in_flight_unit_vector_syncs() && Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !service.has_in_flight_unit_vector_syncs(),
        "background unit-vector sync must finish within 2s"
    );
    assert_eq!(
        embedder.doc_batch_calls.load(Ordering::SeqCst),
        1,
        "deduplicated background queue must spawn exactly ONE embed batch across Turn 1 & Turn 1b"
    );

    // Turn 2: fresh unit-level vectors are now ready and cached -> hits unit vector cleanly
    // without queueing another background sync.
    let turn2 = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "打听圣殿地窖里的神秘暗语。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                sync_unit_vectors_inline: false,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Turn 2 plan succeeds");

    assert!(
        turn2.trace.unit_vector_hits_count > 0,
        "Turn 2 must hit freshly synced unit-level vector: {:?}",
        turn2.trace.diagnostics
    );
    assert!(
        turn2.trace.background_vector_sync_queued.is_empty(),
        "Turn 2 must not re-queue an already-synced book: {:?}",
        turn2.trace.background_vector_sync_queued
    );
    assert!(
        turn2.brief.text.contains("TAIL_BG_VECTOR_FACT_909"),
        "Turn 2 must recall tail semantic fact via unit-level vector:\n{}",
        turn2.brief.text
    );
    assert_eq!(embedder.doc_batch_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn partial_dimension_partition_falls_back_to_entry_vectors_when_auto_sync_off() {
    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::{
        compute_unit_vector_hash, unit_vector_collection_id,
    };
    use crate::services::world_info_engine_service::entry_vector_hash;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorMetadata,
        VectorRecord, VectorRepository,
    };

    struct PartialDimEmbedder {
        dimension: AtomicUsize,
        doc_embed_calls: AtomicUsize,
        query_embed_calls: AtomicUsize,
    }

    impl PartialDimEmbedder {
        fn new(dimension: usize) -> Self {
            Self {
                dimension: AtomicUsize::new(dimension),
                doc_embed_calls: AtomicUsize::new(0),
                query_embed_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for PartialDimEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            let dim = self.dimension.load(Ordering::SeqCst);
            if req.is_query {
                self.query_embed_calls.fetch_add(1, Ordering::SeqCst);
                let mut q = vec![0.0_f32; dim];
                q[1] = 1.0;
                return Ok(vec![q; req.texts.len()]);
            }
            self.doc_embed_calls.fetch_add(1, Ordering::SeqCst);
            Ok(req
                .texts
                .iter()
                .map(|text| {
                    let mut v = vec![0.0_f32; dim];
                    if text.contains("PARTIAL_DIM_FALLBACK_FACT_707") {
                        v[0] = 0.435_89;
                        v[1] = 0.90;
                    } else {
                        v[0] = 1.0;
                    }
                    v
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());
    let embedder = Arc::new(PartialDimEmbedder::new(4));
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "部分维度分区兜底书";
    let e1 = make_entry(
        book,
        1,
        "港口日常表",
        &["冷门词甲"],
        "日常潮汐与货物记录。",
        false,
    );
    let e2 = make_entry(
        book,
        2,
        "星图密匣",
        &["冷门词乙"],
        "青铜徽章背面的暗纹编号是「PARTIAL_DIM_FALLBACK_FACT_707」。",
        false,
    );
    let e1_sha = e1.content_sha256.clone();
    let e2_sha = e2.content_sha256.clone();
    wi_repo.inner.put_book(book, 1, vec![e1, e2]).await;

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let ctx = EmbeddingSourceContext::local_default(model);
    let unit_scope = ctx.scope(&unit_vector_collection_id(book));
    let entry_scope = ctx.scope(&format!("wi:{book}"));

    // 1. Compile and sync BOTH uid=1 & uid=2 into `wi_units:{book}` at `dim = 4`.
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: true,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("initial dim=4 compile succeeds");
    assert_eq!(
        vector_repo
            .list_hashes_for_dimension(&unit_scope, 4)
            .await
            .unwrap()
            .len(),
        2
    );

    // 2. Seed legacy `wi:{book}` with BOTH uid=1 & uid=2 at `dim = 8`.
    let mut e1_dim8 = vec![0.0_f32; 8];
    e1_dim8[0] = 1.0;
    let mut e2_dim8 = vec![0.0_f32; 8];
    e2_dim8[0] = 0.435_89;
    e2_dim8[1] = 0.90;
    vector_repo
        .upsert(
            &entry_scope,
            vec![
                VectorRecord {
                    metadata: VectorMetadata {
                        hash: entry_vector_hash(1, &e1_sha),
                        text: "1".to_string(),
                        index: 1,
                    },
                    embedding: e1_dim8.clone(),
                },
                VectorRecord {
                    metadata: VectorMetadata {
                        hash: entry_vector_hash(2, &e2_sha),
                        text: "2".to_string(),
                        index: 2,
                    },
                    embedding: e2_dim8,
                },
            ],
        )
        .await
        .unwrap();

    // 3. Seed `wi_units:{book}` at `dim = 8` with ONLY uid=1 (so `dim = 8` is non-empty yet
    //    incomplete — uid=2 is missing from `wi_units:{book}` at `dim = 8`!).
    let headers = wi_repo
        .list_entry_headers_for_books(&[book.to_string()])
        .await
        .unwrap();
    let h1 = headers.iter().find(|h| h.uid == 1).expect("uid=1 header");
    let u1_list = compiler_repo
        .list_compiled_units_for_entries(&[(book.to_string(), 1)])
        .await
        .unwrap();
    let u1 = u1_list.first().expect("uid=1 unit");
    let u1_hash = compute_unit_vector_hash(u1, h1);
    vector_repo
        .upsert(
            &unit_scope,
            vec![VectorRecord {
                metadata: VectorMetadata {
                    hash: u1_hash,
                    text: u1.unit_id.clone(),
                    index: 1,
                },
                embedding: e1_dim8,
            }],
        )
        .await
        .unwrap();

    assert_eq!(
        vector_repo
            .list_hashes_for_dimension(&unit_scope, 8)
            .await
            .unwrap()
            .len(),
        1,
        "wi_units dim=8 must be non-empty but incomplete (only uid=1)"
    );

    // 4. Switch embedder to `dim = 8` with `auto_vector_index_enabled: false` and query for
    //    uid=2: must NOT silently drop uid=2 — must merge legacy `wi:{book}` fallback!
    embedder.dimension.store(8, Ordering::SeqCst);
    embedder.doc_embed_calls.store(0, Ordering::SeqCst);
    embedder.query_embed_calls.store(0, Ordering::SeqCst);

    let turn = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "探听遗迹深处那枚神秘令牌的来历。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: false,
                sync_unit_vectors_inline: false,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("partial dimension partition query succeeds");

    assert_eq!(
        embedder.doc_embed_calls.load(Ordering::SeqCst),
        0,
        "auto_vector_index_enabled=false must never re-embed documents"
    );
    assert!(
        turn.trace.diagnostics.iter().any(|d| d.contains(&format!(
            "vector: dimension_partition_partial[{book}] query_dim=8"
        ))),
        "expected partial dimension partition diagnostic, got: {:?}",
        turn.trace.diagnostics
    );
    assert!(
        turn.brief.text.contains("PARTIAL_DIM_FALLBACK_FACT_707"),
        "uid=2 must be recovered via legacy `wi:{{book}}` entry-level fallback instead of being silently dropped:\n{}",
        turn.brief.text
    );

    // 5. With `auto_vector_index_enabled: true` and `sync_unit_vectors_inline: false`, the
    //    partial dim=8 partition must ALSO recover uid=2 immediately via `wi:{book}` fallback
    //    while queueing a non-blocking background rebuild of `wi_units:{book}` in dim=8!
    let turn_bg = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "探听遗迹深处那枚神秘令牌的来历。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                sync_unit_vectors_inline: false,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("non-blocking partial dimension partition query succeeds");

    assert!(
        turn_bg.brief.text.contains("PARTIAL_DIM_FALLBACK_FACT_707"),
        "non-blocking turn must still recover uid=2 via legacy `wi:{{book}}` fallback while bg sync runs:\n{}",
        turn_bg.brief.text
    );
    assert_eq!(
        turn_bg.trace.background_vector_sync_queued,
        vec![book.to_string()]
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while service.has_in_flight_unit_vector_syncs() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!service.has_in_flight_unit_vector_syncs());
    assert_eq!(
        vector_repo
            .list_hashes_for_dimension(&unit_scope, 8)
            .await
            .unwrap()
            .len(),
        2,
        "background sync must finish backfilling uid=2 into wi_units dim=8 partition"
    );

    // 6. Follow-up turn now hits `wi_units:{book}` directly at dim=8 with zero background syncs!
    let turn_healed = service
        .plan_world_context(
            &PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "探听遗迹深处那枚神秘令牌的来历。".to_string(),
                token_budget: 2_000,
                auto_vector_index_enabled: true,
                sync_unit_vectors_inline: false,
                enable_atomic_closure: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("post-heal dim=8 turn succeeds");

    assert_eq!(turn_healed.trace.unit_vector_hits_count, 1);
    assert!(turn_healed.trace.background_vector_sync_queued.is_empty());
    assert!(
        turn_healed
            .brief
            .text
            .contains("PARTIAL_DIM_FALLBACK_FACT_707")
    );
}

#[tokio::test]
async fn background_vector_sync_converges_when_third_dimension_arrives_during_second_pass() {
    use std::time::{Duration, Instant};
    use tokio::sync::Notify;

    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorRepository,
    };

    struct GatedMultiDimEmbedder {
        dimension: AtomicUsize,
        doc_call_index: AtomicUsize,
        observed_doc_dims: std::sync::Mutex<Vec<usize>>,
        pass1_entered: Notify,
        pass1_release: Notify,
        pass2_entered: Notify,
        pass2_release: Notify,
    }

    impl GatedMultiDimEmbedder {
        fn new(initial_dim: usize) -> Self {
            Self {
                dimension: AtomicUsize::new(initial_dim),
                doc_call_index: AtomicUsize::new(0),
                observed_doc_dims: std::sync::Mutex::new(Vec::new()),
                pass1_entered: Notify::new(),
                pass1_release: Notify::new(),
                pass2_entered: Notify::new(),
                pass2_release: Notify::new(),
            }
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for GatedMultiDimEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            let dim = self.dimension.load(Ordering::SeqCst);
            if req.is_query {
                let mut q = vec![0.0_f32; dim];
                q[0] = 1.0;
                return Ok(vec![q; req.texts.len()]);
            }

            let call_num = self.doc_call_index.fetch_add(1, Ordering::SeqCst) + 1;
            self.observed_doc_dims
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(dim);

            match call_num {
                1 => {
                    self.pass1_entered.notify_one();
                    self.pass1_release.notified().await;
                }
                2 => {
                    self.pass2_entered.notify_one();
                    self.pass2_release.notified().await;
                }
                _ => {}
            }

            Ok(req
                .texts
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let mut v = vec![0.0_f32; dim];
                    v[idx % dim] = 1.0;
                    v
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());
    let embedder = Arc::new(GatedMultiDimEmbedder::new(4));
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "后台三代维度收敛测试书";
    wi_repo
        .inner
        .put_book(
            book,
            1,
            vec![
                make_entry(
                    book,
                    1,
                    "星港日志甲",
                    &["冷门词甲"],
                    "第一条世界观设定用于验证多维后台同步收敛。",
                    false,
                ),
                make_entry(
                    book,
                    2,
                    "星港日志乙",
                    &["冷门词乙"],
                    "第二条世界观设定用于验证第三维度不丢更新。",
                    false,
                ),
            ],
        )
        .await;

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let unit_scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    // Compile IR first without populating vectors so background passes drive all embedding calls.
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("IR compile without vectors succeeds");

    // Step 1: Enqueue initial background sync at dim = 4 and wait until pass 1 is paused inside embed().
    let mut diags = Vec::new();
    let queued1 = service.schedule_background_unit_vector_sync(
        &[book.to_string()],
        model,
        Some(4),
        &mut diags,
    );
    assert_eq!(queued1, vec![book.to_string()]);
    tokio::time::timeout(Duration::from_secs(2), embedder.pass1_entered.notified())
        .await
        .expect("pass 1 (dim=4) must enter embed()");
    assert!(service.has_in_flight_unit_vector_syncs());
    assert!(service.is_book_unit_vector_sync_in_flight(book, &unit_scope.profile));

    // Step 2: While pass 1 (dim = 4) is active, switch embedder to dim = 8 and enqueue targeted Some(8).
    embedder.dimension.store(8, Ordering::SeqCst);
    let queued2 = service.schedule_background_unit_vector_sync(
        &[book.to_string()],
        model,
        Some(8),
        &mut diags,
    );
    assert!(
        queued2.is_empty(),
        "second request while in-flight must coalesce into the active slot: {queued2:?}"
    );

    // Step 3: Release pass 1 and wait until pass 2 (dim = 8) begins and pauses at the pass-2 barrier.
    embedder.pass1_release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), embedder.pass2_entered.notified())
        .await
        .expect("pass 2 (dim=8) must enter embed()");
    assert!(service.has_in_flight_unit_vector_syncs());
    assert!(service.is_book_unit_vector_sync_in_flight(book, &unit_scope.profile));

    // Step 4: While pass 2 (dim = 8) is actively executing, switch embedder to dim = 12 and
    // enqueue targeted Some(12), followed by a generic None request to prove no downgrade occurs.
    embedder.dimension.store(12, Ordering::SeqCst);
    let queued3 = service.schedule_background_unit_vector_sync(
        &[book.to_string()],
        model,
        Some(12),
        &mut diags,
    );
    assert!(
        queued3.is_empty(),
        "third dimension arrival during pass 2 must coalesce into active slot: {queued3:?}"
    );
    let queued_generic =
        service.schedule_background_unit_vector_sync(&[book.to_string()], model, None, &mut diags);
    assert!(
        queued_generic.is_empty(),
        "generic follow-up while in-flight must not spawn duplicate task or downgrade Some(12)"
    );

    // Step 5: Release pass 2 and wait for the single background task to drain all pending passes.
    embedder.pass2_release.notify_one();
    let deadline = Instant::now() + Duration::from_secs(2);
    while service.has_in_flight_unit_vector_syncs() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !service.has_in_flight_unit_vector_syncs(),
        "background sync must converge and clear in-flight state within 2s"
    );
    assert!(!service.is_book_unit_vector_sync_in_flight(book, &unit_scope.profile));

    // Verify all three dimension partitions (especially dim=12!) were populated with zero lost updates.
    let dim4_hashes = vector_repo
        .list_hashes_for_dimension(&unit_scope, 4)
        .await
        .unwrap();
    let dim8_hashes = vector_repo
        .list_hashes_for_dimension(&unit_scope, 8)
        .await
        .unwrap();
    let dim12_hashes = vector_repo
        .list_hashes_for_dimension(&unit_scope, 12)
        .await
        .unwrap();
    assert_eq!(dim4_hashes.len(), 2, "dim=4 partition must be populated");
    assert_eq!(dim8_hashes.len(), 2, "dim=8 partition must be populated");
    assert_eq!(
        dim12_hashes.len(),
        2,
        "dim=12 partition must be 100% populated rather than silently dropped during pass 2"
    );
    assert_eq!(
        *embedder
            .observed_doc_dims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        vec![4, 8, 12],
        "single background task must converge cleanly across passes 4 -> 8 -> 12"
    );
}

#[tokio::test]
async fn background_unit_vector_sync_uses_micro_batches_of_at_most_4() {
    use std::time::{Duration, Instant};

    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorRepository,
    };

    struct BatchSizeRecordingEmbedder {
        doc_batch_sizes: std::sync::Mutex<Vec<usize>>,
    }

    impl BatchSizeRecordingEmbedder {
        fn new() -> Self {
            Self {
                doc_batch_sizes: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for BatchSizeRecordingEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if !req.is_query {
                self.doc_batch_sizes
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(req.texts.len());
            }
            Ok(req
                .texts
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let mut v = vec![0.0_f32; 4];
                    v[idx % 4] = 1.0;
                    v
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());
    let embedder = Arc::new(BatchSizeRecordingEmbedder::new());
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "后台微批向量测试书";
    let entries: Vec<WorldEntry> = (1..=10)
        .map(|uid| {
            make_entry(
                book,
                uid,
                &format!("条目{uid}"),
                &[&format!("关键词{uid}")],
                &format!("用于验证后台微批同步的第 {uid} 条独特世界观设定。"),
                false,
            )
        })
        .collect();
    wi_repo.inner.put_book(book, 1, entries).await;

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let unit_scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("IR compile without inline vector sync succeeds");

    let mut diags = Vec::new();
    let queued =
        service.schedule_background_unit_vector_sync(&[book.to_string()], model, None, &mut diags);
    assert_eq!(queued, vec![book.to_string()]);

    let deadline = Instant::now() + Duration::from_secs(2);
    while service.has_in_flight_unit_vector_syncs() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !service.has_in_flight_unit_vector_syncs(),
        "background micro-batch sync must finish within 2s"
    );

    let recorded_batches = embedder
        .doc_batch_sizes
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert!(
        !recorded_batches.is_empty(),
        "background sync must execute document embedding batches"
    );
    assert!(
        recorded_batches.iter().all(|&size| size > 0 && size <= 4),
        "every background embed_local batch must have size <= 4, got: {recorded_batches:?}"
    );
    assert_eq!(
        recorded_batches,
        vec![4, 4, 2],
        "10 units must split into [4, 4, 2] background micro-batches"
    );

    let stored_hashes = vector_repo.list_hashes(&unit_scope).await.unwrap();
    assert_eq!(stored_hashes.len(), 10, "all 10 units must be indexed");

    let mut cache_diags = Vec::new();
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 1, 10)
            .is_some(),
        "warm sync cache must record completed revision=1"
    );
    assert!(
        service
            .is_unit_vector_sync_cache_valid_on_store(book, &unit_scope, 1, 10, &mut cache_diags)
            .await,
        "warm sync cache must validate cleanly against stored unit vectors"
    );
}

#[tokio::test]
async fn background_unit_vector_sync_yields_to_active_foreground_query() {
    use std::time::{Duration, Instant};
    use tokio::sync::Notify;

    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorRepository,
    };

    struct TimestampTrackingEmbedder {
        doc_embed_calls: AtomicUsize,
        first_doc_embed_started_at: std::sync::Mutex<Option<Instant>>,
        first_doc_embed_entered: Notify,
    }

    impl TimestampTrackingEmbedder {
        fn new() -> Self {
            Self {
                doc_embed_calls: AtomicUsize::new(0),
                first_doc_embed_started_at: std::sync::Mutex::new(None),
                first_doc_embed_entered: Notify::new(),
            }
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for TimestampTrackingEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if !req.is_query {
                let prev = self.doc_embed_calls.fetch_add(1, Ordering::SeqCst);
                if prev == 0 {
                    *self
                        .first_doc_embed_started_at
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
                    self.first_doc_embed_entered.notify_one();
                }
            }
            Ok(req
                .texts
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let mut v = vec![0.0_f32; 4];
                    v[idx % 4] = 1.0;
                    v
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());
    let embedder = Arc::new(TimestampTrackingEmbedder::new());
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let book = "前台查询优先让渡测试书";
    let entries: Vec<WorldEntry> = (1..=8)
        .map(|uid| {
            make_entry(
                book,
                uid,
                &format!("让渡条目{uid}"),
                &[&format!("让渡词{uid}")],
                &format!("用于验证后台微批等待前台查询释放的第 {uid} 条设定。"),
                false,
            )
        })
        .collect();
    wi_repo.inner.put_book(book, 1, entries).await;

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let unit_scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("IR compile succeeds");

    // Hold a foreground query guard before scheduling background unit-vector sync.
    let fg_guard = service.begin_foreground_vector_query();

    let mut diags = Vec::new();
    let queued =
        service.schedule_background_unit_vector_sync(&[book.to_string()], model, None, &mut diags);
    assert_eq!(queued, vec![book.to_string()]);
    assert!(service.has_in_flight_unit_vector_syncs());

    // While the foreground guard is held (well below the 500ms ceiling), background sync must not embed.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        embedder.doc_embed_calls.load(Ordering::SeqCst),
        0,
        "background sync must pause before embedding while foreground query guard is active"
    );

    // Releasing the guard must immediately wake the waiting background sync without waiting for the 500ms cap.
    let released_at = Instant::now();
    drop(fg_guard);

    tokio::time::timeout(
        Duration::from_millis(250),
        embedder.first_doc_embed_entered.notified(),
    )
    .await
    .expect("background sync must wake promptly after foreground guard drops");

    let deadline = Instant::now() + Duration::from_secs(2);
    while service.has_in_flight_unit_vector_syncs() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !service.has_in_flight_unit_vector_syncs(),
        "background sync must complete promptly after foreground query finishes"
    );

    let first_started = embedder
        .first_doc_embed_started_at
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .expect("first document embed timestamp recorded");
    assert!(
        first_started >= released_at,
        "background embedding must not begin before foreground guard release"
    );
    assert!(
        first_started.saturating_duration_since(released_at) < Duration::from_millis(200),
        "background sync must wake via notify_waiters rather than waiting out the 500ms timeout"
    );
    assert_eq!(embedder.doc_embed_calls.load(Ordering::SeqCst), 2);
    assert_eq!(vector_repo.list_hashes(&unit_scope).await.unwrap().len(), 8);
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 1, 8)
            .is_some()
    );
}

#[tokio::test]
async fn background_unit_vector_sync_aborts_cleanly_when_book_revision_changes_mid_flight() {
    use std::sync::atomic::AtomicBool;

    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorRepository,
    };

    struct RevisionMutatingEmbedder {
        wi_repo: Arc<CountingIndexedWorldInfoRepo>,
        book_name: String,
        mutated_entries: Vec<WorldEntry>,
        next_revision: i64,
        trigger_once: AtomicBool,
        doc_batch_calls: AtomicUsize,
        doc_texts_embedded: AtomicUsize,
    }

    #[async_trait]
    impl LocalEmbeddingRepository for RevisionMutatingEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if !req.is_query {
                self.doc_batch_calls.fetch_add(1, Ordering::SeqCst);
                self.doc_texts_embedded
                    .fetch_add(req.texts.len(), Ordering::SeqCst);
                if self.trigger_once.swap(false, Ordering::SeqCst) {
                    // Simulate a concurrent user edit bumping the book revision mid-flight during batch 1.
                    self.wi_repo
                        .inner
                        .put_book(
                            &self.book_name,
                            self.next_revision,
                            self.mutated_entries.clone(),
                        )
                        .await;
                }
            }
            Ok(req
                .texts
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let mut v = vec![0.0_f32; 4];
                    v[idx % 4] = 1.0;
                    v
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());

    let book = "后台版本变更中断测试书";
    let entries_rev1: Vec<WorldEntry> = (1..=12)
        .map(|uid| {
            make_entry(
                book,
                uid,
                &format!("旧版条目{uid}"),
                &[&format!("旧词{uid}")],
                &format!("用于验证修订号变更时中断后台微批的第 {uid} 条内容。"),
                false,
            )
        })
        .collect();
    let mut entries_rev2 = entries_rev1.clone();
    entries_rev2[0] = make_entry(
        book,
        1,
        "新版条目1",
        &["新词1"],
        "用户在后台同步中途编辑了第一条设定并推进了版本。",
        false,
    );
    wi_repo.inner.put_book(book, 1, entries_rev1).await;

    let embedder = Arc::new(RevisionMutatingEmbedder {
        wi_repo: wi_repo.clone(),
        book_name: book.to_string(),
        mutated_entries: entries_rev2,
        next_revision: 2,
        trigger_once: AtomicBool::new(true),
        doc_batch_calls: AtomicUsize::new(0),
        doc_texts_embedded: AtomicUsize::new(0),
    });
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let unit_scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("IR compile succeeds");

    let mut diags = Vec::new();
    let synced = service
        .sync_unit_vectors_for_books_with_mode(&[book.to_string()], model, None, true, &mut diags)
        .await
        .expect("stale-revision abort returns Ok with partial count");

    assert_eq!(
        synced, 0,
        "background sync must abort before upserting batch 1 once revision changes mid-embed"
    );
    assert_eq!(
        embedder.doc_batch_calls.load(Ordering::SeqCst),
        1,
        "must stop before running micro-batches 2 and 3"
    );
    assert_eq!(embedder.doc_texts_embedded.load(Ordering::SeqCst), 4);
    assert!(
        diags.iter().any(|d| d.contains(&format!(
            "vector: background_sync_aborted_stale[{book}] (start_rev=1, latest_rev=Some(2))"
        ))),
        "expected background_sync_aborted_stale diagnostic, got: {diags:?}"
    );
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 1, 12)
            .is_none(),
        "stale revision=1 must NEVER be marked complete in sync cache after mid-flight abort"
    );
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 2, 12)
            .is_none(),
        "uncompiled revision=2 must not be marked complete either"
    );
    assert_eq!(
        vector_repo.list_hashes(&unit_scope).await.unwrap().len(),
        0,
        "stale batch 1 embeddings must not be upserted after revision bumped during embed"
    );
}

#[tokio::test]
async fn background_unit_vector_sync_single_batch_aborts_before_upsert_on_revision_change() {
    use std::sync::atomic::AtomicBool;

    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorRepository,
    };

    struct SingleBatchMutatingEmbedder {
        wi_repo: Arc<CountingIndexedWorldInfoRepo>,
        book_name: String,
        mutated_entries: Vec<WorldEntry>,
        trigger_once: AtomicBool,
        doc_batch_calls: AtomicUsize,
        doc_texts_embedded: AtomicUsize,
    }

    #[async_trait]
    impl LocalEmbeddingRepository for SingleBatchMutatingEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if !req.is_query {
                self.doc_batch_calls.fetch_add(1, Ordering::SeqCst);
                self.doc_texts_embedded
                    .fetch_add(req.texts.len(), Ordering::SeqCst);
                if self.trigger_once.swap(false, Ordering::SeqCst) {
                    self.wi_repo
                        .inner
                        .put_book(&self.book_name, 2, self.mutated_entries.clone())
                        .await;
                }
            }
            Ok(req
                .texts
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let mut v = vec![0.0_f32; 4];
                    v[idx % 4] = 1.0;
                    v
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());

    let book = "后台单批版本变更中断测试书";
    let entries_rev1: Vec<WorldEntry> = (1..=3)
        .map(|uid| {
            make_entry(
                book,
                uid,
                &format!("单批旧版条目{uid}"),
                &[&format!("单批旧词{uid}")],
                &format!(
                    "用于验证单微批后台同步在 embed 期间版本变更时取消写入的第 {uid} 条设定。"
                ),
                false,
            )
        })
        .collect();
    let mut entries_rev2 = entries_rev1.clone();
    entries_rev2[0] = make_entry(
        book,
        1,
        "单批新版条目1",
        &["单批新词1"],
        "单微批后台同步期间第一条设定已被编辑并推进到版本 2。",
        false,
    );
    wi_repo.inner.put_book(book, 1, entries_rev1).await;

    let embedder = Arc::new(SingleBatchMutatingEmbedder {
        wi_repo: wi_repo.clone(),
        book_name: book.to_string(),
        mutated_entries: entries_rev2,
        trigger_once: AtomicBool::new(true),
        doc_batch_calls: AtomicUsize::new(0),
        doc_texts_embedded: AtomicUsize::new(0),
    });
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let unit_scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("IR compile succeeds");

    let mut diags = Vec::new();
    let synced = service
        .sync_unit_vectors_for_books_with_mode(&[book.to_string()], model, None, true, &mut diags)
        .await
        .expect("single-batch stale-revision abort returns Ok(0)");

    assert_eq!(synced, 0, "single-batch stale sync must upsert 0 vectors");
    assert_eq!(embedder.doc_batch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(embedder.doc_texts_embedded.load(Ordering::SeqCst), 3);
    assert!(
        vector_repo
            .list_hashes(&unit_scope)
            .await
            .unwrap()
            .is_empty(),
        "0 vectors must be upserted into wi_units:{{book}} when single batch turns stale"
    );
    assert!(
        diags.iter().any(|d| d.contains(&format!(
            "vector: background_sync_aborted_stale[{book}] (start_rev=1, latest_rev=Some(2))"
        ))),
        "expected background_sync_aborted_stale diagnostic, got: {diags:?}"
    );
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 1, 3)
            .is_none(),
        "stale revision=1 must be invalidated and never marked complete"
    );
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 2, 3)
            .is_none(),
        "uncompiled revision=2 must not be marked complete"
    );
}

#[tokio::test]
async fn background_unit_vector_sync_final_batch_aborts_before_upsert_on_revision_change() {
    use std::collections::HashSet;

    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::{
        compute_unit_vector_hash, unit_vector_collection_id,
    };
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorRepository,
    };

    struct FinalBatchMutatingEmbedder {
        wi_repo: Arc<CountingIndexedWorldInfoRepo>,
        book_name: String,
        mutated_entries: Vec<WorldEntry>,
        doc_batch_calls: AtomicUsize,
        doc_texts_embedded: AtomicUsize,
    }

    #[async_trait]
    impl LocalEmbeddingRepository for FinalBatchMutatingEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if !req.is_query {
                let call_idx = self.doc_batch_calls.fetch_add(1, Ordering::SeqCst) + 1;
                self.doc_texts_embedded
                    .fetch_add(req.texts.len(), Ordering::SeqCst);
                if call_idx == 2 {
                    // Mutate revision during the 2nd (final) micro-batch of [4, 2].
                    self.wi_repo
                        .inner
                        .put_book(&self.book_name, 2, self.mutated_entries.clone())
                        .await;
                }
            }
            Ok(req
                .texts
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let mut v = vec![0.0_f32; 4];
                    v[idx % 4] = 1.0;
                    v
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());

    let book = "后台末批版本变更中断测试书";
    let entries_rev1: Vec<WorldEntry> = (1..=6)
        .map(|uid| {
            make_entry(
                book,
                uid,
                &format!("末批旧版条目{uid}"),
                &[&format!("末批旧词{uid}")],
                &format!(
                    "用于验证双微批 [4, 2] 的第 2 批 embed 期间版本变更时取消写入的第 {uid} 条设定。"
                ),
                false,
            )
        })
        .collect();
    let mut entries_rev2 = entries_rev1.clone();
    entries_rev2[5] = make_entry(
        book,
        6,
        "末批新版条目6",
        &["末批新词6"],
        "末批 embed 期间第 6 条设定已被用户编辑并推进到版本 2。",
        false,
    );
    wi_repo.inner.put_book(book, 1, entries_rev1).await;

    let embedder = Arc::new(FinalBatchMutatingEmbedder {
        wi_repo: wi_repo.clone(),
        book_name: book.to_string(),
        mutated_entries: entries_rev2,
        doc_batch_calls: AtomicUsize::new(0),
        doc_texts_embedded: AtomicUsize::new(0),
    });
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let unit_scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("IR compile succeeds");

    let headers_by_uid: HashMap<i64, WorldEntryHeader> = wi_repo
        .list_entry_headers_for_books(&[book.to_string()])
        .await
        .unwrap()
        .into_iter()
        .map(|h| (h.uid, h))
        .collect();
    let compiled_units = compiler_repo
        .list_compiled_units(&[book.to_string()])
        .await
        .unwrap();
    let batch1_expected_hashes: HashSet<i64> = compiled_units
        .iter()
        .filter(|u| (1..=4).contains(&u.uid))
        .map(|u| compute_unit_vector_hash(u, &headers_by_uid[&u.uid]))
        .collect();
    let batch2_expected_hashes: HashSet<i64> = compiled_units
        .iter()
        .filter(|u| (5..=6).contains(&u.uid))
        .map(|u| compute_unit_vector_hash(u, &headers_by_uid[&u.uid]))
        .collect();
    assert_eq!(batch1_expected_hashes.len(), 4);
    assert_eq!(batch2_expected_hashes.len(), 2);

    let mut diags = Vec::new();
    let synced = service
        .sync_unit_vectors_for_books_with_mode(&[book.to_string()], model, None, true, &mut diags)
        .await
        .expect("final-batch stale-revision abort returns Ok with batch-1 count");

    assert_eq!(
        synced, 4,
        "only batch 1's 4 fresh vectors may be counted as synced"
    );
    assert_eq!(embedder.doc_batch_calls.load(Ordering::SeqCst), 2);
    assert_eq!(embedder.doc_texts_embedded.load(Ordering::SeqCst), 6);

    let stored_hashes: HashSet<i64> = vector_repo
        .list_hashes(&unit_scope)
        .await
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        stored_hashes, batch1_expected_hashes,
        "only batch 1's 4 hashes may exist in vector store; batch 2's 2 stale hashes must not be upserted"
    );
    assert!(
        batch2_expected_hashes
            .iter()
            .all(|h| !stored_hashes.contains(h)),
        "none of batch 2's stale vectors may be upserted"
    );
    assert!(
        diags.iter().any(|d| d.contains(&format!(
            "vector: background_sync_aborted_stale[{book}] (start_rev=1, latest_rev=Some(2))"
        ))),
        "expected background_sync_aborted_stale diagnostic, got: {diags:?}"
    );
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 1, 6)
            .is_none(),
        "stale revision=1 must NOT be marked complete after final-batch abort"
    );
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 2, 6)
            .is_none(),
        "uncompiled revision=2 must NOT be marked complete"
    );
}

#[tokio::test]
async fn background_unit_vector_sync_aborts_before_upsert_when_book_deleted_mid_embed() {
    use std::sync::atomic::AtomicBool;

    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorRepository,
    };

    struct BookDeletingEmbedder {
        wi_repo: Arc<CountingIndexedWorldInfoRepo>,
        book_name: String,
        trigger_once: AtomicBool,
        doc_batch_calls: AtomicUsize,
    }

    #[async_trait]
    impl LocalEmbeddingRepository for BookDeletingEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if !req.is_query {
                self.doc_batch_calls.fetch_add(1, Ordering::SeqCst);
                if self.trigger_once.swap(false, Ordering::SeqCst) {
                    self.wi_repo
                        .inner
                        .delete_world_info(&self.book_name)
                        .await
                        .expect("mock delete succeeds");
                }
            }
            Ok(req
                .texts
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let mut v = vec![0.0_f32; 4];
                    v[idx % 4] = 1.0;
                    v
                })
                .collect())
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
    let vector_repo = Arc::new(InMemoryCosineVectorRepo::default());

    let book = "后台删书中断测试书";
    let entries: Vec<WorldEntry> = (1..=3)
        .map(|uid| {
            make_entry(
                book,
                uid,
                &format!("待删条目{uid}"),
                &[&format!("待删词{uid}")],
                &format!("用于验证后台 embed 期间世界书被删除时取消写入的第 {uid} 条设定。"),
                false,
            )
        })
        .collect();
    wi_repo.inner.put_book(book, 1, entries).await;

    let embedder = Arc::new(BookDeletingEmbedder {
        wi_repo: wi_repo.clone(),
        book_name: book.to_string(),
        trigger_once: AtomicBool::new(true),
        doc_batch_calls: AtomicUsize::new(0),
    });
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let unit_scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: false,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("IR compile succeeds");

    let mut diags = Vec::new();
    let synced = service
        .sync_unit_vectors_for_books_with_mode(&[book.to_string()], model, None, true, &mut diags)
        .await
        .expect("book deletion mid-embed aborts cleanly");

    assert_eq!(synced, 0, "deleted book must upsert 0 vectors");
    assert_eq!(embedder.doc_batch_calls.load(Ordering::SeqCst), 1);
    assert!(
        vector_repo
            .list_hashes(&unit_scope)
            .await
            .unwrap()
            .is_empty(),
        "0 vectors must be upserted after book is deleted mid-embed"
    );
    assert!(
        diags.iter().any(|d| d.contains(&format!(
            "vector: background_sync_aborted_stale[{book}] (start_rev=1, latest_rev=None)"
        ))),
        "expected background_sync_aborted_stale with latest_rev=None, got: {diags:?}"
    );
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 1, 3)
            .is_none(),
        "deleted book must stay invalidated in sync cache"
    );
}

#[tokio::test]
async fn background_unit_vector_sync_warm_noop_aborts_before_cache_mark_on_revision_change() {
    use std::sync::atomic::AtomicBool;

    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorMatch,
        VectorRecord, VectorRepository, VectorScope,
    };

    struct CountingDummyEmbedder {
        doc_batch_calls: AtomicUsize,
    }

    #[async_trait]
    impl LocalEmbeddingRepository for CountingDummyEmbedder {
        async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            if !req.is_query {
                self.doc_batch_calls.fetch_add(1, Ordering::SeqCst);
            }
            Ok(req
                .texts
                .iter()
                .enumerate()
                .map(|(idx, _)| {
                    let mut v = vec![0.0_f32; 4];
                    v[idx % 4] = 1.0;
                    v
                })
                .collect())
        }
    }

    struct RevisionMutatingOnListHashesRepo {
        inner: InMemoryCosineVectorRepo,
        wi_repo: Arc<CountingIndexedWorldInfoRepo>,
        book_name: String,
        mutated_entries: Vec<WorldEntry>,
        armed: AtomicBool,
    }

    #[async_trait]
    impl VectorRepository for RevisionMutatingOnListHashesRepo {
        async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
            let hashes = self.inner.list_hashes(scope).await?;
            if self.armed.swap(false, Ordering::SeqCst) {
                self.wi_repo
                    .inner
                    .put_book(&self.book_name, 2, self.mutated_entries.clone())
                    .await;
            }
            Ok(hashes)
        }

        async fn list_hashes_for_dimension(
            &self,
            scope: &VectorScope,
            dimension: usize,
        ) -> Result<Vec<i64>, DomainError> {
            self.inner.list_hashes_for_dimension(scope, dimension).await
        }

        async fn upsert(
            &self,
            scope: &VectorScope,
            records: Vec<VectorRecord>,
        ) -> Result<(), DomainError> {
            self.inner.upsert(scope, records).await
        }

        async fn delete_hashes(
            &self,
            scope: &VectorScope,
            hashes: &[i64],
        ) -> Result<(), DomainError> {
            self.inner.delete_hashes(scope, hashes).await
        }

        async fn query(
            &self,
            scope: &VectorScope,
            embedding: Vec<f32>,
            limit: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            self.inner.query(scope, embedding, limit).await
        }

        async fn purge_collection(&self, collection_id: &str) -> Result<(), DomainError> {
            self.inner.purge_collection(collection_id).await
        }

        async fn purge_all(&self) -> Result<(), DomainError> {
            self.inner.purge_all().await
        }
    }

    let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
    let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());

    let book = "后台空跑缓存发布前校验测试书";
    let entries_rev1: Vec<WorldEntry> = (1..=2)
        .map(|uid| {
            make_entry(
                book,
                uid,
                &format!("热态条目{uid}"),
                &[&format!("热态词{uid}")],
                &format!("用于验证后台 warm no-op 路径在标记缓存前检测版本变更的第 {uid} 条设定。"),
                false,
            )
        })
        .collect();
    let mut entries_rev2 = entries_rev1.clone();
    entries_rev2[0] = make_entry(
        book,
        1,
        "热态新版条目1",
        &["热态新词1"],
        "后台 warm no-op 期间推进到版本 2。",
        false,
    );
    wi_repo.inner.put_book(book, 1, entries_rev1).await;

    let vector_repo = Arc::new(RevisionMutatingOnListHashesRepo {
        inner: InMemoryCosineVectorRepo::default(),
        wi_repo: wi_repo.clone(),
        book_name: book.to_string(),
        mutated_entries: entries_rev2,
        armed: AtomicBool::new(false),
    });
    let embedder = Arc::new(CountingDummyEmbedder {
        doc_batch_calls: AtomicUsize::new(0),
    });
    let embedding_service = build_test_embedding_service(embedder.clone());

    let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
        .with_vector_recall(vector_repo.clone(), embedding_service);

    let model = LocalEmbeddingModel::Qwen3Embedding06B;
    let unit_scope =
        EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));

    // Populate vectors cleanly for rev=1, then clear the in-memory sync cache to trigger warm no-op.
    service
        .compile_books(
            &[book.to_string()],
            &CompileBooksOptions {
                sync_unit_vectors: true,
                local_embedding_model: model,
                ..Default::default()
            },
            None,
        )
        .await
        .expect("initial compile + vector sync succeeds");
    assert_eq!(embedder.doc_batch_calls.load(Ordering::SeqCst), 1);

    service.invalidate_unit_vector_sync_cache_for_book(book);
    embedder.doc_batch_calls.store(0, Ordering::SeqCst);
    vector_repo.armed.store(true, Ordering::SeqCst);

    let mut diags = Vec::new();
    let synced = service
        .sync_unit_vectors_for_books_with_mode(&[book.to_string()], model, None, true, &mut diags)
        .await
        .expect("warm no-op stale-revision abort returns Ok(0)");

    assert_eq!(synced, 0);
    assert_eq!(
        embedder.doc_batch_calls.load(Ordering::SeqCst),
        0,
        "warm no-op path must not invoke local embedding"
    );
    assert!(
        diags.iter().any(|d| d.contains(&format!(
            "vector: background_sync_aborted_stale[{book}] (start_rev=1, latest_rev=Some(2))"
        ))),
        "expected background_sync_aborted_stale diagnostic on warm no-op path, got: {diags:?}"
    );
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 1, 2)
            .is_none(),
        "stale revision=1 must NOT be marked complete on warm no-op path"
    );
    assert!(
        service
            .is_unit_vector_sync_cached(book, &unit_scope.profile, 2, 2)
            .is_none(),
        "uncompiled revision=2 must NOT be marked complete"
    );
}

#[tokio::test]
async fn background_unit_vector_sync_aborts_before_stale_delete_on_revision_change() {
    use std::sync::atomic::AtomicBool;

    use crate::services::embedding_service::EmbeddingSourceContext;
    use crate::services::world_compiler_service::offline_compiler::unit_vector_collection_id;
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorMatch,
        VectorMetadata, VectorRecord, VectorRepository, VectorScope,
    };

    /// Simulates a concurrent newer-revision write landing right as a stale rev=1 background
    /// task calls `list_hashes`: advances the book to rev=2 and upserts `newer_rev2_hash`
    /// into the underlying vector store, then tracks whether `delete_hashes` is ever called.
    struct ConcurrentNewerWriteOnListHashesRepo {
        inner: InMemoryCosineVectorRepo,
        wi_repo: Arc<CountingIndexedWorldInfoRepo>,
        book_name: String,
        rev2_entries: Vec<WorldEntry>,
        newer_rev2_hash: i64,
        armed: AtomicBool,
        delete_calls: AtomicUsize,
    }

    #[async_trait]
    impl VectorRepository for ConcurrentNewerWriteOnListHashesRepo {
        async fn upsert(
            &self,
            scope: &VectorScope,
            records: Vec<VectorRecord>,
        ) -> Result<(), DomainError> {
            self.inner.upsert(scope, records).await
        }

        async fn query(
            &self,
            scope: &VectorScope,
            embedding: Vec<f32>,
            limit: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            self.inner.query(scope, embedding, limit).await
        }

        async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
            if self.armed.swap(false, Ordering::SeqCst) {
                self.wi_repo
                    .inner
                    .put_book(&self.book_name, 2, self.rev2_entries.clone())
                    .await;
                self.inner
                    .upsert(
                        scope,
                        vec![VectorRecord {
                            metadata: VectorMetadata {
                                hash: self.newer_rev2_hash,
                                text: "rev2_unit".to_string(),
                                index: 1,
                            },
                            embedding: vec![1.0, 0.0, 0.0, 0.0],
                        }],
                    )
                    .await?;
            }
            self.inner.list_hashes(scope).await
        }

        async fn delete_hashes(
            &self,
            scope: &VectorScope,
            hashes: &[i64],
        ) -> Result<(), DomainError> {
            self.delete_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.delete_hashes(scope, hashes).await
        }

        async fn purge_collection(&self, collection_id: &str) -> Result<(), DomainError> {
            self.inner.purge_collection(collection_id).await
        }

        async fn purge_all(&self) -> Result<(), DomainError> {
            self.inner.purge_all().await
        }

        async fn list_hashes_for_dimension(
            &self,
            scope: &VectorScope,
            dimension: usize,
        ) -> Result<Vec<i64>, DomainError> {
            self.inner.list_hashes_for_dimension(scope, dimension).await
        }
    }

    struct ZeroCallEmbedder {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LocalEmbeddingRepository for ZeroCallEmbedder {
        async fn embed(&self, _req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
    }

    let model = LocalEmbeddingModel::Qwen3Embedding06B;

    // Case 1: Non-empty desired_units stale-diff `delete_hashes` path.
    {
        let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
        let book = "后台删旧前版本复核_非空分支";
        let rev1_entries = vec![make_entry(
            book,
            1,
            "旧版条目",
            &["旧版词"],
            "rev1 正文内容，用于在 list_hashes 期间并发推进到 rev2。",
            false,
        )];
        let rev2_entries = vec![make_entry(
            book,
            1,
            "新版条目",
            &["新版词"],
            "rev2 已被另一路径同步写入向量库的新版内容。",
            false,
        )];
        wi_repo.inner.put_book(book, 1, rev1_entries).await;

        let newer_rev2_hash = 9_999_002_i64;
        let vector_repo = Arc::new(ConcurrentNewerWriteOnListHashesRepo {
            inner: InMemoryCosineVectorRepo::default(),
            wi_repo: wi_repo.clone(),
            book_name: book.to_string(),
            rev2_entries,
            newer_rev2_hash,
            armed: AtomicBool::new(false),
            delete_calls: AtomicUsize::new(0),
        });
        let embedder = Arc::new(ZeroCallEmbedder {
            calls: AtomicUsize::new(0),
        });
        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_vector_recall(
                vector_repo.clone(),
                build_test_embedding_service(embedder.clone()),
            );

        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    sync_unit_vectors: false,
                    local_embedding_model: model,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("rev1 IR compile succeeds");

        vector_repo.armed.store(true, Ordering::SeqCst);
        let mut diags = Vec::new();
        let synced = service
            .sync_unit_vectors_for_books_with_mode(
                &[book.to_string()],
                model,
                None,
                true,
                &mut diags,
            )
            .await
            .expect("stale background sync aborts cleanly");

        assert_eq!(synced, 0);
        assert_eq!(
            vector_repo.delete_calls.load(Ordering::SeqCst),
            0,
            "stale rev=1 background task must NOT delete newer rev=2 hashes"
        );
        assert_eq!(embedder.calls.load(Ordering::SeqCst), 0);

        let scope =
            EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));
        let stored_hashes = vector_repo.inner.list_hashes(&scope).await.unwrap();
        assert_eq!(
            stored_hashes,
            vec![newer_rev2_hash],
            "newer rev=2 vector hash must remain intact"
        );
        assert!(
            diags.iter().any(|d| d.contains(&format!(
                "vector: background_sync_aborted_stale[{book}] (start_rev=1, latest_rev=Some(2))"
            ))),
            "expected stale-abort diagnostic, got: {diags:?}"
        );
        assert!(
            service
                .is_unit_vector_sync_cached(book, &scope.profile, 1, 1)
                .is_none()
        );
    }

    // Case 2: Empty `eligible_headers_by_uid` full-clear `delete_hashes` path.
    {
        let wi_repo = Arc::new(CountingIndexedWorldInfoRepo::default());
        let compiler_repo = Arc::new(CountingIndexedWorldCompilerRepo::default());
        let book = "后台删旧前版本复核_空集合分支";
        let mut disabled_rev1 = make_entry(
            book,
            1,
            "禁用条目",
            &["禁用词"],
            "rev1 时被禁用，导致 eligible_headers_by_uid 为空。",
            false,
        );
        disabled_rev1.disabled = true;
        let enabled_rev2 = make_entry(
            book,
            1,
            "重新启用条目",
            &["启用词"],
            "rev2 时重新启用并由其他路径写入新向量。",
            false,
        );
        wi_repo.inner.put_book(book, 1, vec![disabled_rev1]).await;

        let newer_rev2_hash = 9_999_003_i64;
        let vector_repo = Arc::new(ConcurrentNewerWriteOnListHashesRepo {
            inner: InMemoryCosineVectorRepo::default(),
            wi_repo: wi_repo.clone(),
            book_name: book.to_string(),
            rev2_entries: vec![enabled_rev2],
            newer_rev2_hash,
            armed: AtomicBool::new(false),
            delete_calls: AtomicUsize::new(0),
        });
        let embedder = Arc::new(ZeroCallEmbedder {
            calls: AtomicUsize::new(0),
        });
        let service = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_vector_recall(
                vector_repo.clone(),
                build_test_embedding_service(embedder.clone()),
            );

        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    sync_unit_vectors: false,
                    local_embedding_model: model,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("rev1 disabled IR compile succeeds");

        vector_repo.armed.store(true, Ordering::SeqCst);
        let mut diags = Vec::new();
        let synced = service
            .sync_unit_vectors_for_books_with_mode(
                &[book.to_string()],
                model,
                None,
                true,
                &mut diags,
            )
            .await
            .expect("empty-eligible stale background sync aborts cleanly");

        assert_eq!(synced, 0);
        assert_eq!(
            vector_repo.delete_calls.load(Ordering::SeqCst),
            0,
            "stale empty-eligible rev=1 background task must NOT delete newer rev=2 hashes"
        );
        assert_eq!(embedder.calls.load(Ordering::SeqCst), 0);

        let scope =
            EmbeddingSourceContext::local_default(model).scope(&unit_vector_collection_id(book));
        let stored_hashes = vector_repo.inner.list_hashes(&scope).await.unwrap();
        assert_eq!(
            stored_hashes,
            vec![newer_rev2_hash],
            "newer rev=2 vector hash must remain intact on empty-eligible path"
        );
        assert!(
            diags.iter().any(|d| d.contains(&format!(
                "vector: background_sync_aborted_stale[{book}] (start_rev=1, latest_rev=Some(2))"
            ))),
            "expected stale-abort diagnostic, got: {diags:?}"
        );
        assert!(
            service
                .is_unit_vector_sync_cached(book, &scope.profile, 1, 1)
                .is_none()
        );
    }
}
