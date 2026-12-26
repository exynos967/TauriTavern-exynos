use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition, TableError};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use tt_domain::errors::DomainError;
use tt_ports::database::PrimaryStorageMaintenance;
use tt_ports::repositories::vector_repository::{
    VectorMatch, VectorMetadata, VectorRecord, VectorRepository, VectorScope,
};

/// Default namespace used by standalone [`RedbVectorRepository`] instances.
pub const DEFAULT_VECTOR_NAMESPACE: &str = "default";

const LEGACY_METADATA_V1: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata_v1");
const LEGACY_VECTORS_V1: TableDefinition<&str, &[u8]> = TableDefinition::new("vectors_v1");

const METADATA_V2: TableDefinition<&str, &[u8]> = TableDefinition::new("metadata_v2");
const VECTORS_V2: TableDefinition<&str, &[u8]> = TableDefinition::new("vectors_v2");
const META_V2: TableDefinition<&str, &[u8]> = TableDefinition::new("meta_v2");

const IN_PLACE_V1_MIGRATED_KEY: &str = "in_place_v1_migrated";
const DEFAULT_REDB_CACHE_BYTES: usize = 32 * 1024 * 1024;
const LEGACY_MIGRATION_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// Shared single-file `redb` vector store supporting multiple strictly isolated logical
/// namespaces (e.g. `"st_vectors"` and `"worldinfo"`) and dimension-partitioned indexes.
pub struct RedbVectorStore {
    database_path: PathBuf,
    cache_size_bytes: usize,
    maintenance: Arc<RwLock<()>>,
    database: Arc<AsyncMutex<Option<Arc<Database>>>>,
}

impl RedbVectorStore {
    pub fn new(database_path: PathBuf) -> Self {
        Self::with_cache_size(database_path, DEFAULT_REDB_CACHE_BYTES)
    }

    pub fn with_cache_size(database_path: PathBuf, cache_size_bytes: usize) -> Self {
        Self {
            database_path,
            cache_size_bytes,
            maintenance: Arc::new(RwLock::new(())),
            database: Arc::new(AsyncMutex::new(None)),
        }
    }

    /// Acquires the exclusive maintenance lock (waiting for or failing fast on
    /// active vector reads/writes) and drops any live `redb::Database` handle so
    /// Sync or Archive operations can safely read or replace `vectors-v2.redb`
    /// without file-lock failures on Windows or stale unlinked inodes on Unix.
    ///
    /// When a live handle must be closed on the blocking pool, the exclusive write
    /// guard is moved into that blocking task so dropping/cancelling the outer
    /// future cannot release the lock before `redb::Database` finishes closing.
    ///
    /// Subsequent vector operations transparently reopen the database after the
    /// returned guard is dropped.
    pub async fn prepare_maintenance_async(
        &self,
        non_blocking: bool,
    ) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
        self.prepare_maintenance_inner(non_blocking, drop).await
    }

    async fn prepare_maintenance_inner<F>(
        &self,
        non_blocking: bool,
        close_database: F,
    ) -> Result<OwnedRwLockWriteGuard<()>, DomainError>
    where
        F: FnOnce(Arc<Database>) + Send + 'static,
    {
        let guard = if non_blocking {
            self.maintenance.clone().try_write_owned().map_err(|_| {
                DomainError::InvalidData(
                    "Vector database is busy; try again after active operations finish".to_string(),
                )
            })?
        } else {
            self.maintenance.clone().write_owned().await
        };

        let previous = self.database.lock().await.take();
        if let Some(database) = previous {
            return tokio::task::spawn_blocking(move || {
                close_database(database);
                guard
            })
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("Vector database close task failed: {error}"))
            });
        }
        Ok(guard)
    }

    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    /// Creates a lightweight namespace-scoped [`VectorRepository`] handle sharing this store's
    /// single underlying `redb` database file.
    pub fn namespaced(
        self: &Arc<Self>,
        namespace: impl Into<String>,
    ) -> NamespacedRedbVectorRepository {
        NamespacedRedbVectorRepository::new(Arc::clone(self), namespace)
    }

    /// Idempotently imports all valid v1 records (`metadata_v1` + `vectors_v1`) from a legacy
    /// `.redb` file (e.g. `tauritavern-v1.redb` or `worldinfo-v1.redb`) into `target_namespace`
    /// inside this unified store.
    ///
    /// Existing v2 records under the same partitioned key are never overwritten, a missing
    /// `legacy_path` cleanly returns `Ok(0)`, and a one-time completion marker is recorded in
    /// `meta_v2` atomically so later `purge_all` calls never resurrect legacy records on restart.
    pub async fn migrate_legacy_redb_file(
        &self,
        legacy_path: &Path,
        target_namespace: &str,
    ) -> Result<usize, DomainError> {
        let namespace = validate_namespace(target_namespace)?.to_owned();
        if !legacy_path.is_file() {
            return Ok(0);
        }

        let legacy_path = legacy_path.to_path_buf();
        let store_path = self.database_path.clone();
        let file_name = legacy_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("legacy")
            .to_owned();
        let marker_key = format!("legacy_file_migrated:{namespace}:{file_name}");
        let suppressed_key = legacy_migration_suppressed_key(&namespace);
        let maint_guard = self.maintenance.clone().read_owned().await;
        let (database, maint_guard) = self.database_with_guard(maint_guard).await?;

        tokio::task::spawn_blocking(move || {
            let _maint_guard = maint_guard;
            let database = database;
            {
                let read_tx = database
                    .begin_read()
                    .map_err(|error| storage_error("read legacy vector migration marker", error))?;
                let meta = read_tx
                    .open_table(META_V2)
                    .map_err(|error| storage_error("open meta_v2 for migration check", error))?;
                if meta
                    .get(marker_key.as_str())
                    .map_err(|error| storage_error("check legacy vector migration marker", error))?
                    .is_some()
                    || meta
                        .get(suppressed_key.as_str())
                        .map_err(|error| {
                            storage_error("check legacy vector suppression marker", error)
                        })?
                        .is_some()
                {
                    return Ok(0);
                }
            }

            let entries = if paths_refer_to_same_file(&legacy_path, &store_path) {
                read_legacy_v1_entries_from_db(database.as_ref(), &namespace)?
            } else {
                let legacy_db = Database::builder()
                    .set_cache_size(LEGACY_MIGRATION_CACHE_BYTES)
                    .open_read_only(&legacy_path)
                    .map_err(|error| {
                        storage_error("open legacy vector database for migration", error)
                    })?;
                read_legacy_v1_entries_from_db(&legacy_db, &namespace)?
            };

            insert_v2_entries_if_absent_with_marker(
                database.as_ref(),
                entries,
                Some(marker_key.as_str()),
                Some(suppressed_key.as_str()),
            )
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Legacy vector migration task failed: {error}"))
        })?
    }

    async fn database_with_guard(
        &self,
        maint_guard: OwnedRwLockReadGuard<()>,
    ) -> Result<(Arc<Database>, OwnedRwLockReadGuard<()>), DomainError> {
        let slot = self.database.clone().lock_owned().await;
        if let Some(existing) = slot.as_ref() {
            let opened = Arc::clone(existing);
            drop(slot);
            return Ok((opened, maint_guard));
        }
        let database_path = self.database_path.clone();
        let cache_size_bytes = self.cache_size_bytes;
        tokio::task::spawn_blocking(move || {
            let mut slot = slot;
            if let Some(parent) = database_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| storage_error("create vector storage directory", error))?;
            }

            let database = Database::builder()
                .set_cache_size(cache_size_bytes)
                .create(&database_path)
                .map_err(|error| storage_error("open vector database", error))?;

            let needs_in_place_migration = {
                let write_tx = database
                    .begin_write()
                    .map_err(|error| storage_error("initialize vector database", error))?;
                let migrated = {
                    write_tx
                        .open_table(METADATA_V2)
                        .map_err(|error| storage_error("initialize metadata_v2 table", error))?;
                    write_tx
                        .open_table(VECTORS_V2)
                        .map_err(|error| storage_error("initialize vectors_v2 table", error))?;
                    let meta = write_tx
                        .open_table(META_V2)
                        .map_err(|error| storage_error("initialize meta_v2 table", error))?;
                    meta.get(IN_PLACE_V1_MIGRATED_KEY)
                        .map_err(|error| storage_error("read vector schema meta", error))?
                        .is_some()
                };
                write_tx
                    .commit()
                    .map_err(|error| storage_error("commit vector database schema", error))?;
                !migrated
            };

            if needs_in_place_migration {
                let legacy_entries =
                    read_legacy_v1_entries_from_db(&database, DEFAULT_VECTOR_NAMESPACE)?;
                if !legacy_entries.is_empty() {
                    insert_v2_entries_if_absent(&database, legacy_entries)?;
                }
                let write_tx = database.begin_write().map_err(|error| {
                    storage_error("record in-place vector migration marker", error)
                })?;
                {
                    let mut meta = write_tx
                        .open_table(META_V2)
                        .map_err(|error| storage_error("open meta_v2 table", error))?;
                    meta.insert(IN_PLACE_V1_MIGRATED_KEY, b"1".as_slice())
                        .map_err(|error| {
                            storage_error("store in-place vector migration marker", error)
                        })?;
                }
                write_tx.commit().map_err(|error| {
                    storage_error("commit in-place vector migration marker", error)
                })?;
            }

            let opened = Arc::new(database);
            *slot = Some(Arc::clone(&opened));
            drop(slot);
            Ok::<(Arc<Database>, OwnedRwLockReadGuard<()>), DomainError>((opened, maint_guard))
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Vector database initialization task failed: {error}"
            ))
        })?
    }

    async fn run_blocking<T, F>(&self, operation: F) -> Result<T, DomainError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Database>) -> Result<T, DomainError> + Send + 'static,
    {
        let maint_guard = self.maintenance.clone().read_owned().await;
        let (database, maint_guard) = self.database_with_guard(maint_guard).await?;
        tokio::task::spawn_blocking(move || {
            let _maint_guard = maint_guard;
            operation(database)
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Vector storage task failed: {error}"))
        })?
    }
}

#[async_trait]
impl PrimaryStorageMaintenance for RedbVectorStore {
    async fn prepare_maintenance(
        &self,
        _close_connections: bool,
        non_blocking: bool,
    ) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
        self.prepare_maintenance_async(non_blocking).await
    }

    async fn prepare_sync_maintenance(
        &self,
        _receiving: bool,
    ) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
        self.prepare_maintenance_async(true).await
    }
}

/// Namespace-scoped [`VectorRepository`] backed by a shared [`RedbVectorStore`].
///
/// Keys are partitioned strictly by `(namespace, collection_id, source+profile, dimension, item_id)`
/// so multiple logical stores (e.g. `"st_vectors"` and `"worldinfo"`) and multiple embedding
/// dimensions coexist in a single `.redb` file without collision or cross-namespace wipes.
pub struct NamespacedRedbVectorRepository {
    store: Arc<RedbVectorStore>,
    namespace: String,
}

impl NamespacedRedbVectorRepository {
    pub fn new(store: Arc<RedbVectorStore>, namespace: impl Into<String>) -> Self {
        Self {
            store,
            namespace: namespace.into(),
        }
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn store(&self) -> &Arc<RedbVectorStore> {
        &self.store
    }

    async fn list_hashes_with_prefix(&self, prefix: String) -> Result<Vec<i64>, DomainError> {
        self.store
            .run_blocking(move |database| {
                let transaction = database
                    .begin_read()
                    .map_err(|error| storage_error("read vector hashes", error))?;
                let table = transaction
                    .open_table(METADATA_V2)
                    .map_err(|error| storage_error("open vector metadata", error))?;

                let mut hashes = Vec::new();
                let end = prefix_end(&prefix);
                for entry in table
                    .range(prefix.as_str()..end.as_str())
                    .map_err(|error| storage_error("scan vector metadata", error))?
                {
                    let (_, value) =
                        entry.map_err(|error| storage_error("read vector metadata", error))?;
                    let metadata = serde_json::from_slice::<VectorMetadata>(value.value())
                        .map_err(|error| storage_error("decode vector metadata", error))?;
                    hashes.push(metadata.hash);
                }
                Ok(hashes)
            })
            .await
    }
}

#[async_trait]
impl VectorRepository for NamespacedRedbVectorRepository {
    async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
        let namespace = validate_namespace(&self.namespace)?;
        let prefix = scope_prefix(namespace, scope);
        self.list_hashes_with_prefix(prefix).await
    }

    async fn list_hashes_for_dimension(
        &self,
        scope: &VectorScope,
        dimension: usize,
    ) -> Result<Vec<i64>, DomainError> {
        let namespace = validate_namespace(&self.namespace)?;
        if dimension == 0 {
            return Err(DomainError::InvalidData(
                "Embedding dimension must not be zero".to_string(),
            ));
        }
        let dimension = u32::try_from(dimension).map_err(|_| {
            DomainError::InvalidData("Embedding dimension is too large".to_string())
        })?;
        let prefix = dimension_prefix(namespace, scope, dimension);
        self.list_hashes_with_prefix(prefix).await
    }

    async fn upsert(
        &self,
        scope: &VectorScope,
        records: Vec<VectorRecord>,
    ) -> Result<(), DomainError> {
        let namespace = validate_namespace(&self.namespace)?;
        if records.is_empty() {
            return Ok(());
        }

        let dimension = validate_records(&records)?;
        let prefix = dimension_prefix(namespace, scope, dimension);
        self.store
            .run_blocking(move |database| {
                let transaction = database
                    .begin_write()
                    .map_err(|error| storage_error("begin vector upsert", error))?;
                {
                    let mut metadata_table = transaction
                        .open_table(METADATA_V2)
                        .map_err(|error| storage_error("open vector metadata", error))?;
                    let mut vector_table = transaction
                        .open_table(VECTORS_V2)
                        .map_err(|error| storage_error("open vector values", error))?;

                    for record in records {
                        let key = format!("{}{}", prefix, item_id(&record));
                        let metadata = serde_json::to_vec(&record.metadata)
                            .map_err(|error| storage_error("encode vector metadata", error))?;
                        let embedding = encode_embedding(&record.embedding);
                        metadata_table
                            .insert(key.as_str(), metadata.as_slice())
                            .map_err(|error| storage_error("store vector metadata", error))?;
                        vector_table
                            .insert(key.as_str(), embedding.as_slice())
                            .map_err(|error| storage_error("store vector value", error))?;
                    }
                }
                transaction
                    .commit()
                    .map_err(|error| storage_error("commit vector upsert", error))
            })
            .await
    }

    async fn delete_hashes(&self, scope: &VectorScope, hashes: &[i64]) -> Result<(), DomainError> {
        let namespace = validate_namespace(&self.namespace)?;
        if hashes.is_empty() {
            return Ok(());
        }

        let prefix = scope_prefix(namespace, scope);
        let hashes = hashes.iter().copied().collect::<HashSet<_>>();
        self.store
            .run_blocking(move |database| {
                let transaction = database
                    .begin_write()
                    .map_err(|error| storage_error("begin vector delete", error))?;
                {
                    let mut metadata_table = transaction
                        .open_table(METADATA_V2)
                        .map_err(|error| storage_error("open vector metadata", error))?;
                    let end = prefix_end(&prefix);
                    let keys = metadata_table
                        .range(prefix.as_str()..end.as_str())
                        .map_err(|error| storage_error("scan vector metadata", error))?
                        .map(|entry| {
                            let (key, value) = entry
                                .map_err(|error| storage_error("read vector metadata", error))?;
                            let metadata = serde_json::from_slice::<VectorMetadata>(value.value())
                                .map_err(|error| storage_error("decode vector metadata", error))?;
                            Ok((key.value().to_string(), metadata.hash))
                        })
                        .collect::<Result<Vec<_>, DomainError>>()?;

                    let mut vector_table = transaction
                        .open_table(VECTORS_V2)
                        .map_err(|error| storage_error("open vector values", error))?;
                    for (key, hash) in keys {
                        if hashes.contains(&hash) {
                            metadata_table
                                .remove(key.as_str())
                                .map_err(|error| storage_error("delete vector metadata", error))?;
                            vector_table
                                .remove(key.as_str())
                                .map_err(|error| storage_error("delete vector value", error))?;
                        }
                    }
                }
                transaction
                    .commit()
                    .map_err(|error| storage_error("commit vector delete", error))
            })
            .await
    }

    async fn query(
        &self,
        scope: &VectorScope,
        embedding: Vec<f32>,
        limit: usize,
    ) -> Result<Vec<VectorMatch>, DomainError> {
        let namespace = validate_namespace(&self.namespace)?;
        validate_embedding(&embedding)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let dimension = u32::try_from(embedding.len()).map_err(|_| {
            DomainError::InvalidData("Embedding dimension is too large".to_string())
        })?;
        let prefix = dimension_prefix(namespace, scope, dimension);

        self.store
            .run_blocking(move |database| {
                let transaction = database
                    .begin_read()
                    .map_err(|error| storage_error("begin vector query", error))?;
                let vectors = transaction
                    .open_table(VECTORS_V2)
                    .map_err(|error| storage_error("open vector values", error))?;

                let mut top_k: BinaryHeap<Reverse<ScoredKey>> =
                    BinaryHeap::with_capacity(limit.min(1024) + 1);
                let end = prefix_end(&prefix);
                for entry in vectors
                    .range(prefix.as_str()..end.as_str())
                    .map_err(|error| storage_error("scan vector values", error))?
                {
                    let (key, value) =
                        entry.map_err(|error| storage_error("read vector value", error))?;
                    let score =
                        dot_product_encoded_embedding(value.value(), &embedding, key.value())?;
                    if top_k.len() < limit {
                        top_k.push(Reverse(ScoredKey {
                            score,
                            key: key.value().to_string(),
                        }));
                    } else if let Some(Reverse(lowest)) = top_k.peek()
                        && score.total_cmp(&lowest.score) == Ordering::Greater
                    {
                        top_k.pop();
                        top_k.push(Reverse(ScoredKey {
                            score,
                            key: key.value().to_string(),
                        }));
                    }
                }

                let mut scored: Vec<ScoredKey> =
                    top_k.into_iter().map(|Reverse(item)| item).collect();
                scored.sort_by(|left, right| right.score.total_cmp(&left.score));

                let metadata = transaction
                    .open_table(METADATA_V2)
                    .map_err(|error| storage_error("open vector metadata", error))?;
                scored
                    .into_iter()
                    .map(|ScoredKey { key, score }| {
                        let value = metadata
                            .get(key.as_str())
                            .map_err(|error| storage_error("read vector metadata", error))?
                            .ok_or_else(|| {
                                DomainError::InternalError(format!(
                                    "Vector index is missing metadata for key {key}"
                                ))
                            })?;
                        let metadata = serde_json::from_slice(value.value())
                            .map_err(|error| storage_error("decode vector metadata", error))?;
                        Ok(VectorMatch { metadata, score })
                    })
                    .collect()
            })
            .await
    }

    async fn purge_collection(&self, collection_id: &str) -> Result<(), DomainError> {
        let namespace = validate_namespace(&self.namespace)?;
        let prefix = collection_prefix(namespace, collection_id);
        self.store
            .run_blocking(move |database| {
                let transaction = database
                    .begin_write()
                    .map_err(|error| storage_error("begin vector collection purge", error))?;
                {
                    let end = prefix_end(&prefix);
                    let mut metadata = transaction
                        .open_table(METADATA_V2)
                        .map_err(|error| storage_error("open vector metadata", error))?;
                    metadata
                        .retain_in(prefix.as_str()..end.as_str(), |_, _| false)
                        .map_err(|error| storage_error("purge vector metadata", error))?;

                    let mut vectors = transaction
                        .open_table(VECTORS_V2)
                        .map_err(|error| storage_error("open vector values", error))?;
                    vectors
                        .retain_in(prefix.as_str()..end.as_str(), |_, _| false)
                        .map_err(|error| storage_error("purge vector values", error))?;
                }
                transaction
                    .commit()
                    .map_err(|error| storage_error("commit vector collection purge", error))
            })
            .await
    }

    async fn purge_all(&self) -> Result<(), DomainError> {
        let namespace = validate_namespace(&self.namespace)?;
        let prefix = namespace_prefix(namespace);
        let suppressed_key = legacy_migration_suppressed_key(namespace);
        self.store
            .run_blocking(move |database| {
                let transaction = database
                    .begin_write()
                    .map_err(|error| storage_error("begin vector purge", error))?;
                {
                    let end = prefix_end(&prefix);
                    let mut metadata = transaction
                        .open_table(METADATA_V2)
                        .map_err(|error| storage_error("open vector metadata", error))?;
                    metadata
                        .retain_in(prefix.as_str()..end.as_str(), |_, _| false)
                        .map_err(|error| storage_error("purge vector metadata", error))?;

                    let mut vectors = transaction
                        .open_table(VECTORS_V2)
                        .map_err(|error| storage_error("open vector values", error))?;
                    vectors
                        .retain_in(prefix.as_str()..end.as_str(), |_, _| false)
                        .map_err(|error| storage_error("purge vector values", error))?;

                    let mut meta = transaction
                        .open_table(META_V2)
                        .map_err(|error| storage_error("open meta_v2 for purge marker", error))?;
                    meta.insert(suppressed_key.as_str(), b"1".as_slice())
                        .map_err(|error| {
                            storage_error("store legacy vector suppression marker", error)
                        })?;
                }
                transaction
                    .commit()
                    .map_err(|error| storage_error("commit vector purge", error))
            })
            .await
    }
}

/// Backwards-compatible standalone `redb` [`VectorRepository`] delegating to an internal
/// [`RedbVectorStore`] under [`DEFAULT_VECTOR_NAMESPACE`].
pub struct RedbVectorRepository {
    inner: NamespacedRedbVectorRepository,
}

impl RedbVectorRepository {
    pub fn new(database_path: PathBuf) -> Self {
        Self::with_cache_size(database_path, DEFAULT_REDB_CACHE_BYTES)
    }

    pub fn with_cache_size(database_path: PathBuf, cache_size_bytes: usize) -> Self {
        let store = Arc::new(RedbVectorStore::with_cache_size(
            database_path,
            cache_size_bytes,
        ));
        Self {
            inner: store.namespaced(DEFAULT_VECTOR_NAMESPACE),
        }
    }
}

#[async_trait]
impl VectorRepository for RedbVectorRepository {
    async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
        self.inner.list_hashes(scope).await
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

    async fn delete_hashes(&self, scope: &VectorScope, hashes: &[i64]) -> Result<(), DomainError> {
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

type MigratedV2Entry = (String, Vec<u8>, Vec<u8>);

fn read_legacy_v1_entries_from_db(
    db: &impl ReadableDatabase,
    target_namespace: &str,
) -> Result<Vec<MigratedV2Entry>, DomainError> {
    let read_tx = db
        .begin_read()
        .map_err(|error| storage_error("begin read on legacy vector database", error))?;

    let metadata_table = match read_tx.open_table(LEGACY_METADATA_V1) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(error) => return Err(storage_error("open legacy metadata_v1 table", error)),
    };
    let vectors_table = match read_tx.open_table(LEGACY_VECTORS_V1) {
        Ok(table) => table,
        Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(error) => return Err(storage_error("open legacy vectors_v1 table", error)),
    };

    let ns_prefix = namespace_prefix(target_namespace);
    let mut entries = Vec::new();
    for row in metadata_table
        .iter()
        .map_err(|error| storage_error("scan legacy metadata_v1 table", error))?
    {
        let (legacy_key, meta_bytes) =
            row.map_err(|error| storage_error("read legacy metadata_v1 row", error))?;
        let key_str = legacy_key.value();
        let Some((col_hash, scope_hash, item_hash)) = parse_legacy_v1_key(key_str) else {
            tracing::warn!(
                legacy_key = key_str,
                "Skipped unrecognized legacy v1 vector key during migration"
            );
            continue;
        };
        let Some(vec_guard) = vectors_table
            .get(key_str)
            .map_err(|error| storage_error("read legacy vectors_v1 value", error))?
        else {
            continue;
        };
        let vec_bytes = vec_guard.value();
        if vec_bytes.is_empty() || !vec_bytes.len().is_multiple_of(4) {
            tracing::warn!(
                legacy_key = key_str,
                byte_len = vec_bytes.len(),
                "Skipped malformed legacy v1 embedding bytes during migration"
            );
            continue;
        }
        let Ok(dimension) = u32::try_from(vec_bytes.len() / 4) else {
            continue;
        };
        let v2_key =
            format!("{ns_prefix}c/{col_hash}/s/{scope_hash}/d/{dimension:010}/{item_hash}");
        entries.push((v2_key, meta_bytes.value().to_vec(), vec_bytes.to_vec()));
    }
    Ok(entries)
}

fn insert_v2_entries_if_absent(
    db: &Database,
    entries: Vec<MigratedV2Entry>,
) -> Result<usize, DomainError> {
    insert_v2_entries_if_absent_with_marker(db, entries, None, None)
}

fn insert_v2_entries_if_absent_with_marker(
    db: &Database,
    entries: Vec<MigratedV2Entry>,
    marker_key: Option<&str>,
    suppressed_key: Option<&str>,
) -> Result<usize, DomainError> {
    let write_tx = db
        .begin_write()
        .map_err(|error| storage_error("begin legacy vector import transaction", error))?;
    let mut imported = 0usize;
    {
        if let Some(suppressed) = suppressed_key {
            let meta = write_tx
                .open_table(META_V2)
                .map_err(|error| storage_error("open meta_v2 for suppression check", error))?;
            if meta
                .get(suppressed)
                .map_err(|error| storage_error("check legacy vector suppression marker", error))?
                .is_some()
            {
                return Ok(0);
            }
        }

        let mut metadata_table = write_tx
            .open_table(METADATA_V2)
            .map_err(|error| storage_error("open metadata_v2 for migration", error))?;
        let mut vectors_table = write_tx
            .open_table(VECTORS_V2)
            .map_err(|error| storage_error("open vectors_v2 for migration", error))?;

        for (v2_key, meta_bytes, vec_bytes) in entries {
            let exists = metadata_table
                .get(v2_key.as_str())
                .map_err(|error| storage_error("check existing metadata_v2 key", error))?
                .is_some();
            if exists {
                continue;
            }
            metadata_table
                .insert(v2_key.as_str(), meta_bytes.as_slice())
                .map_err(|error| storage_error("import migrated vector metadata", error))?;
            vectors_table
                .insert(v2_key.as_str(), vec_bytes.as_slice())
                .map_err(|error| storage_error("import migrated vector embedding", error))?;
            imported += 1;
        }
        if let Some(key) = marker_key {
            let mut meta = write_tx
                .open_table(META_V2)
                .map_err(|error| storage_error("open meta_v2 for migration marker", error))?;
            meta.insert(key, b"1".as_slice())
                .map_err(|error| storage_error("store legacy vector migration marker", error))?;
        }
    }
    write_tx
        .commit()
        .map_err(|error| storage_error("commit legacy vector migration", error))?;
    Ok(imported)
}

fn legacy_migration_suppressed_key(namespace: &str) -> String {
    format!("namespace_purged_legacy:{namespace}")
}

fn parse_legacy_v1_key(key: &str) -> Option<(&str, &str, &str)> {
    let mut parts = key.split('/');
    let p0 = parts.next()?;
    let col_hash = parts.next()?;
    let p2 = parts.next()?;
    let scope_hash = parts.next()?;
    let item_hash = parts.next()?;
    if parts.next().is_some()
        || p0 != "c"
        || p2 != "s"
        || col_hash.is_empty()
        || scope_hash.is_empty()
        || item_hash.is_empty()
    {
        return None;
    }
    Some((col_hash, scope_hash, item_hash))
}

fn paths_refer_to_same_file(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn validate_namespace(namespace: &str) -> Result<&str, DomainError> {
    let trimmed = namespace.trim();
    if trimmed.is_empty() {
        return Err(DomainError::InvalidData(
            "Vector namespace must not be empty".to_string(),
        ));
    }
    Ok(trimmed)
}

fn validate_records(records: &[VectorRecord]) -> Result<u32, DomainError> {
    let dimension = records[0].embedding.len();
    if dimension > u32::MAX as usize {
        return Err(DomainError::InvalidData(
            "Embedding dimension is too large".to_string(),
        ));
    }
    for record in records {
        validate_embedding(&record.embedding)?;
        if record.embedding.len() != dimension {
            return Err(DomainError::InvalidData(
                "Embedding batch contains mixed dimensions".to_string(),
            ));
        }
    }
    Ok(dimension as u32)
}

fn validate_embedding(embedding: &[f32]) -> Result<(), DomainError> {
    if embedding.is_empty() {
        return Err(DomainError::InvalidData(
            "Embedding must not be empty".to_string(),
        ));
    }
    if embedding.iter().any(|value| !value.is_finite()) {
        return Err(DomainError::InvalidData(
            "Embedding contains a non-finite value".to_string(),
        ));
    }
    if embedding
        .iter()
        .map(|value| f64::from(*value).powi(2))
        .sum::<f64>()
        <= f64::EPSILON
    {
        return Err(DomainError::InvalidData(
            "Embedding must not be a zero vector".to_string(),
        ));
    }
    Ok(())
}

fn namespace_prefix(namespace: &str) -> String {
    format!("n/{}/", sha256_hex(namespace.as_bytes()))
}

fn collection_prefix(namespace: &str, collection_id: &str) -> String {
    format!(
        "{}c/{}/",
        namespace_prefix(namespace),
        sha256_hex(collection_id.as_bytes())
    )
}

fn scope_identity_hash(scope: &VectorScope) -> String {
    let mut identity = Sha256::new();
    identity.update((scope.source.len() as u64).to_le_bytes());
    identity.update(scope.source.as_bytes());
    identity.update((scope.profile.len() as u64).to_le_bytes());
    identity.update(scope.profile.as_bytes());
    hex_digest(identity.finalize())
}

fn scope_prefix(namespace: &str, scope: &VectorScope) -> String {
    format!(
        "{}s/{}/",
        collection_prefix(namespace, &scope.collection_id),
        scope_identity_hash(scope)
    )
}

fn dimension_prefix(namespace: &str, scope: &VectorScope, dimension: u32) -> String {
    format!("{}d/{dimension:010}/", scope_prefix(namespace, scope))
}

fn item_id(record: &VectorRecord) -> String {
    let mut identity = Sha256::new();
    identity.update(record.metadata.hash.to_le_bytes());
    identity.update(record.metadata.index.to_le_bytes());
    identity.update(record.metadata.text.as_bytes());
    hex_digest(identity.finalize())
}

fn prefix_end(prefix: &str) -> String {
    format!("{prefix}~")
}

fn sha256_hex(value: &[u8]) -> String {
    hex_digest(Sha256::digest(value))
}

fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = digest.as_ref();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn encode_embedding(embedding: &[f32]) -> Vec<u8> {
    embedding
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

struct ScoredKey {
    score: f32,
    key: String,
}

impl PartialEq for ScoredKey {
    fn eq(&self, other: &Self) -> bool {
        self.score.total_cmp(&other.score) == Ordering::Equal && self.key == other.key
    }
}

impl Eq for ScoredKey {}

impl PartialOrd for ScoredKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScoredKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.key.cmp(&self.key))
    }
}

/// Validates and computes the dot product directly over little-endian `f32` bytes without
/// allocating an intermediate `Vec<f32>` per stored vector.
fn dot_product_encoded_embedding(
    bytes: &[u8],
    query: &[f32],
    key: &str,
) -> Result<f32, DomainError> {
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err(DomainError::InternalError(
            "Vector index contains malformed embedding bytes".to_string(),
        ));
    }
    if chunks.is_empty() {
        return Err(DomainError::InvalidData(
            "Embedding must not be empty".to_string(),
        ));
    }
    if chunks.len() != query.len() {
        return Err(DomainError::InternalError(format!(
            "Vector index contains an invalid dimension for key {key}"
        )));
    }
    let mut dot = 0.0f32;
    let mut norm_sq = 0.0f64;
    for (chunk, &q) in chunks.iter().zip(query) {
        let value = f32::from_le_bytes(*chunk);
        if !value.is_finite() {
            return Err(DomainError::InvalidData(
                "Embedding contains a non-finite value".to_string(),
            ));
        }
        norm_sq += f64::from(value).powi(2);
        dot += value * q;
    }
    if norm_sq <= f64::EPSILON {
        return Err(DomainError::InvalidData(
            "Embedding must not be a zero vector".to_string(),
        ));
    }
    Ok(dot)
}

fn storage_error(action: &str, error: impl std::fmt::Display) -> DomainError {
    DomainError::InternalError(format!("Failed to {action}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(hash: i64, text: &str, embedding: Vec<f32>) -> VectorRecord {
        VectorRecord {
            metadata: VectorMetadata {
                hash,
                text: text.to_string(),
                index: 0,
            },
            embedding,
        }
    }

    fn seed_legacy_v1_redb(path: &Path, scope: &VectorScope, records: &[VectorRecord]) {
        const LEGACY_SCOPES_V1: TableDefinition<&str, u32> = TableDefinition::new("scopes_v1");
        let db = Database::create(path).expect("create legacy v1 redb");
        let tx = db.begin_write().expect("begin legacy v1 write");
        {
            let mut scopes = tx.open_table(LEGACY_SCOPES_V1).expect("open scopes_v1");
            let mut meta = tx.open_table(LEGACY_METADATA_V1).expect("open metadata_v1");
            let mut vecs = tx.open_table(LEGACY_VECTORS_V1).expect("open vectors_v1");
            let v1_prefix = format!(
                "c/{}/s/{}/",
                sha256_hex(scope.collection_id.as_bytes()),
                scope_identity_hash(scope)
            );
            if let Some(first) = records.first() {
                scopes
                    .insert(v1_prefix.as_str(), first.embedding.len() as u32)
                    .expect("insert scope dim");
            }
            for rec in records {
                let key = format!("{v1_prefix}{}", item_id(rec));
                let encoded_meta = serde_json::to_vec(&rec.metadata).expect("encode meta");
                let encoded_vec = encode_embedding(&rec.embedding);
                meta.insert(key.as_str(), encoded_meta.as_slice())
                    .expect("insert legacy meta");
                vecs.insert(key.as_str(), encoded_vec.as_slice())
                    .expect("insert legacy vec");
            }
        }
        tx.commit().expect("commit legacy v1 redb");
    }

    #[tokio::test]
    async fn exact_query_is_idempotent_and_purge_is_collection_scoped() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = RedbVectorRepository::new(temp.path().join("index.redb"));
        let scope = VectorScope {
            collection_id: "chat-a".to_string(),
            source: "test".to_string(),
            profile: "model-a".to_string(),
        };
        let other_scope = VectorScope {
            collection_id: "chat-b".to_string(),
            ..scope.clone()
        };

        repository
            .upsert(
                &scope,
                vec![
                    record(1, "east", vec![1.0, 0.0]),
                    record(2, "north", vec![0.0, 1.0]),
                ],
            )
            .await
            .unwrap();
        repository
            .upsert(&scope, vec![record(1, "east", vec![1.0, 0.0])])
            .await
            .unwrap();
        repository
            .upsert(&other_scope, vec![record(3, "west", vec![-1.0, 0.0])])
            .await
            .unwrap();

        assert_eq!(repository.list_hashes(&scope).await.unwrap().len(), 2);
        let matches = repository.query(&scope, vec![1.0, 0.0], 2).await.unwrap();
        assert_eq!(matches[0].metadata.hash, 1);
        assert_eq!(matches[0].score, 1.0);

        repository.delete_hashes(&scope, &[1]).await.unwrap();
        assert_eq!(repository.list_hashes(&scope).await.unwrap(), vec![2]);

        repository.purge_collection("chat-a").await.unwrap();
        assert!(repository.list_hashes(&scope).await.unwrap().is_empty());
        assert_eq!(repository.list_hashes(&other_scope).await.unwrap(), vec![3]);

        drop(repository);
        let reopened = RedbVectorRepository::new(temp.path().join("index.redb"));
        assert_eq!(reopened.list_hashes(&other_scope).await.unwrap(), vec![3]);
    }

    #[tokio::test]
    async fn concurrent_writers_commit_complete_transactions() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = Arc::new(RedbVectorRepository::new(temp.path().join("index.redb")));
        let first = VectorScope {
            collection_id: "first".to_string(),
            source: "test".to_string(),
            profile: "model".to_string(),
        };
        let second = VectorScope {
            collection_id: "second".to_string(),
            ..first.clone()
        };

        tokio::try_join!(
            repository.upsert(&first, vec![record(1, "one", vec![1.0, 0.0])]),
            repository.upsert(&second, vec![record(2, "two", vec![0.0, 1.0])]),
        )
        .unwrap();

        assert_eq!(repository.list_hashes(&first).await.unwrap(), vec![1]);
        assert_eq!(repository.list_hashes(&second).await.unwrap(), vec![2]);
    }

    #[tokio::test]
    async fn namespaces_on_single_redb_file_are_strictly_isolated_under_purge_all_and_purge_collection()
     {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = Arc::new(RedbVectorStore::new(temp.path().join("vectors-v2.redb")));
        let st_repo = store.namespaced("st_vectors");
        let wi_repo = store.namespaced("worldinfo");

        // Deliberately use the EXACT SAME collection_id/source/profile across both namespaces.
        let shared_scope = VectorScope {
            collection_id: "shared-collection".to_string(),
            source: "local".to_string(),
            profile: "qwen3".to_string(),
        };

        st_repo
            .upsert(&shared_scope, vec![record(10, "st-chunk", vec![1.0, 0.0])])
            .await
            .unwrap();
        wi_repo
            .upsert(
                &shared_scope,
                vec![
                    record(20, "wi-entry-1", vec![0.0, 1.0]),
                    record(21, "wi-entry-2", vec![1.0, 0.0]),
                ],
            )
            .await
            .unwrap();

        // Purging the same collection_id in `st_vectors` must NOT touch `worldinfo`.
        st_repo.purge_collection("shared-collection").await.unwrap();
        assert!(st_repo.list_hashes(&shared_scope).await.unwrap().is_empty());
        assert_eq!(wi_repo.list_hashes(&shared_scope).await.unwrap().len(), 2);

        // Re-seed `st_vectors` and invoke `purge_all()` on `st_vectors`: `worldinfo` stays 100% intact.
        st_repo
            .upsert(&shared_scope, vec![record(11, "st-again", vec![1.0, 0.0])])
            .await
            .unwrap();
        st_repo.purge_all().await.unwrap();
        assert!(st_repo.list_hashes(&shared_scope).await.unwrap().is_empty());

        let mut wi_hashes = wi_repo.list_hashes(&shared_scope).await.unwrap();
        wi_hashes.sort();
        assert_eq!(wi_hashes, vec![20, 21]);
        let wi_hits = wi_repo
            .query(&shared_scope, vec![0.0, 1.0], 2)
            .await
            .unwrap();
        assert_eq!(wi_hits.len(), 2);
        assert_eq!(wi_hits[0].metadata.hash, 20);
    }

    #[tokio::test]
    async fn dimension_partitioning_prevents_cross_dimension_conflict_and_bleed() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = Arc::new(RedbVectorStore::new(temp.path().join("vectors-v2.redb")));
        let wi_repo = store.namespaced("worldinfo");

        let scope = VectorScope {
            collection_id: "lorebook-main".to_string(),
            source: "openai".to_string(),
            profile: "custom-endpoint".to_string(),
        };

        // Insert 384-dim and 1024-dim vectors under the EXACT SAME collection + source + profile.
        let mut emb_384 = vec![0.0f32; 384];
        emb_384[0] = 1.0;
        let mut emb_1024 = vec![0.0f32; 1024];
        emb_1024[0] = 1.0;

        wi_repo
            .upsert(&scope, vec![record(384, "small-model", emb_384.clone())])
            .await
            .expect("upsert 384-dim");
        wi_repo
            .upsert(&scope, vec![record(1024, "large-model", emb_1024.clone())])
            .await
            .expect("upsert 1024-dim on same scope without conflict");

        // Queries strictly partition by dimension: zero errors, zero cross-dimension bleed.
        let hits_384 = wi_repo.query(&scope, emb_384, 5).await.unwrap();
        assert_eq!(hits_384.len(), 1);
        assert_eq!(hits_384[0].metadata.hash, 384);

        let hits_1024 = wi_repo.query(&scope, emb_1024, 5).await.unwrap();
        assert_eq!(hits_1024.len(), 1);
        assert_eq!(hits_1024[0].metadata.hash, 1024);

        // Unindexed dimension returns empty cleanly instead of failing.
        let mut emb_512 = vec![0.0f32; 512];
        emb_512[0] = 1.0;
        let hits_512 = wi_repo.query(&scope, emb_512, 5).await.unwrap();
        assert!(hits_512.is_empty());
    }

    #[tokio::test]
    async fn migrate_legacy_redb_file_imports_v1_stores_cleanly_and_idempotently() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let legacy_st_path = temp.path().join("tauritavern-v1.redb");
        let legacy_wi_path = temp.path().join("worldinfo-v1.redb");
        let unified_v2_path = temp.path().join("vectors-v2.redb");

        let st_scope = VectorScope {
            collection_id: "chat-legacy".to_string(),
            source: "local".to_string(),
            profile: "qwen3".to_string(),
        };
        let wi_scope = VectorScope {
            collection_id: "worldbook-legacy".to_string(),
            source: "local".to_string(),
            profile: "qwen3".to_string(),
        };

        seed_legacy_v1_redb(
            &legacy_st_path,
            &st_scope,
            &[
                record(100, "legacy-chat-1", vec![1.0, 0.0]),
                record(101, "legacy-chat-2", vec![0.0, 1.0]),
            ],
        );
        seed_legacy_v1_redb(
            &legacy_wi_path,
            &wi_scope,
            &[record(200, "legacy-lore-1", vec![0.0, 0.0, 1.0])],
        );

        let store = Arc::new(RedbVectorStore::new(unified_v2_path));

        // Missing legacy path is a clean no-op.
        let missing = store
            .migrate_legacy_redb_file(&temp.path().join("nonexistent.redb"), "st_vectors")
            .await
            .unwrap();
        assert_eq!(missing, 0);

        let st_migrated = store
            .migrate_legacy_redb_file(&legacy_st_path, "st_vectors")
            .await
            .expect("migrate legacy st_vectors");
        assert_eq!(st_migrated, 2);

        let wi_migrated = store
            .migrate_legacy_redb_file(&legacy_wi_path, "worldinfo")
            .await
            .expect("migrate legacy worldinfo");
        assert_eq!(wi_migrated, 1);

        // Re-running migration is strictly idempotent (0 newly imported records).
        assert_eq!(
            store
                .migrate_legacy_redb_file(&legacy_st_path, "st_vectors")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .migrate_legacy_redb_file(&legacy_wi_path, "worldinfo")
                .await
                .unwrap(),
            0
        );

        // Both migrated namespaces are queryable and strictly isolated inside `vectors-v2.redb`.
        let st_repo = store.namespaced("st_vectors");
        let wi_repo = store.namespaced("worldinfo");

        let st_hits = st_repo.query(&st_scope, vec![1.0, 0.0], 2).await.unwrap();
        assert_eq!(st_hits.len(), 2);
        assert_eq!(st_hits[0].metadata.hash, 100);

        let wi_hits = wi_repo
            .query(&wi_scope, vec![0.0, 0.0, 1.0], 2)
            .await
            .unwrap();
        assert_eq!(wi_hits.len(), 1);
        assert_eq!(wi_hits[0].metadata.hash, 200);

        // Purging migrated `st_vectors` preserves migrated `worldinfo`.
        st_repo.purge_all().await.unwrap();
        assert!(st_repo.list_hashes(&st_scope).await.unwrap().is_empty());
        assert_eq!(wi_repo.list_hashes(&wi_scope).await.unwrap(), vec![200]);

        // Re-running migration after purge must NOT resurrect purged legacy records.
        assert_eq!(
            store
                .migrate_legacy_redb_file(&legacy_st_path, "st_vectors")
                .await
                .unwrap(),
            0
        );
        assert!(st_repo.list_hashes(&st_scope).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn purge_all_after_failed_legacy_migration_suppresses_resurrection_on_retry() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let legacy_st_path = temp.path().join("tauritavern-v1.redb");
        let legacy_wi_path = temp.path().join("worldinfo-v1.redb");
        let unified_v2_path = temp.path().join("vectors-v2.redb");

        let st_scope = VectorScope {
            collection_id: "chat-corrupt-then-fixed".to_string(),
            source: "local".to_string(),
            profile: "qwen3".to_string(),
        };
        let wi_scope = VectorScope {
            collection_id: "worldinfo-unaffected".to_string(),
            source: "local".to_string(),
            profile: "qwen3".to_string(),
        };

        // 1. Corrupt/non-redb legacy file causes initial migration to fail without setting per-file marker.
        std::fs::write(&legacy_st_path, b"not-a-valid-redb-file").expect("write corrupt legacy");
        let store = Arc::new(RedbVectorStore::new(unified_v2_path.clone()));
        assert!(
            store
                .migrate_legacy_redb_file(&legacy_st_path, "st_vectors")
                .await
                .is_err()
        );

        // 2. User purges the namespace; suppression marker must be persisted atomically.
        let st_repo = store.namespaced("st_vectors");
        st_repo.purge_all().await.expect("purge_all succeeds");

        // 3. Legacy file later becomes readable (valid v1 redb with records).
        std::fs::remove_file(&legacy_st_path).expect("remove corrupt file");
        seed_legacy_v1_redb(
            &legacy_st_path,
            &st_scope,
            &[
                record(501, "resurrected-1", vec![1.0, 0.0]),
                record(502, "resurrected-2", vec![0.0, 1.0]),
            ],
        );

        // 4. Subsequent migration attempt (both live store and fresh reopened store simulating restart)
        // must return Ok(0) and leave `"st_vectors"` completely empty.
        assert_eq!(
            store
                .migrate_legacy_redb_file(&legacy_st_path, "st_vectors")
                .await
                .unwrap(),
            0
        );
        assert!(st_repo.list_hashes(&st_scope).await.unwrap().is_empty());

        drop(st_repo);
        drop(store);

        let restarted_store = Arc::new(RedbVectorStore::new(unified_v2_path));
        assert_eq!(
            restarted_store
                .migrate_legacy_redb_file(&legacy_st_path, "st_vectors")
                .await
                .unwrap(),
            0
        );
        let restarted_st_repo = restarted_store.namespaced("st_vectors");
        assert!(
            restarted_st_repo
                .list_hashes(&st_scope)
                .await
                .unwrap()
                .is_empty()
        );

        // 5. Suppression is strictly namespace-scoped: `"worldinfo"` still migrates normally.
        seed_legacy_v1_redb(
            &legacy_wi_path,
            &wi_scope,
            &[record(601, "worldinfo-entry", vec![0.0, 1.0])],
        );
        assert_eq!(
            restarted_store
                .migrate_legacy_redb_file(&legacy_wi_path, "worldinfo")
                .await
                .unwrap(),
            1
        );
        let wi_repo = restarted_store.namespaced("worldinfo");
        assert_eq!(wi_repo.list_hashes(&wi_scope).await.unwrap(), vec![601]);
    }

    #[tokio::test]
    async fn list_hashes_for_dimension_isolates_hashes_per_embedding_dimension() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = Arc::new(RedbVectorStore::new(temp.path().join("vectors-v2.redb")));
        let wi_repo = store.namespaced("worldinfo");

        let scope = VectorScope {
            collection_id: "lorebook-dim-check".to_string(),
            source: "openai".to_string(),
            profile: "custom-endpoint".to_string(),
        };

        let mut emb_384_a = vec![0.0f32; 384];
        emb_384_a[0] = 1.0;
        let mut emb_384_b = vec![0.0f32; 384];
        emb_384_b[1] = 1.0;
        let mut emb_1024 = vec![0.0f32; 1024];
        emb_1024[0] = 1.0;

        // Invalid dimensions fail fast with DomainError::InvalidData.
        assert!(matches!(
            wi_repo.list_hashes_for_dimension(&scope, 0).await,
            Err(DomainError::InvalidData(_))
        ));
        #[cfg(target_pointer_width = "64")]
        assert!(matches!(
            wi_repo
                .list_hashes_for_dimension(&scope, (u32::MAX as usize) + 1)
                .await,
            Err(DomainError::InvalidData(_))
        ));

        // Insert 384-dim vectors only.
        wi_repo
            .upsert(
                &scope,
                vec![
                    record(10, "small-a", emb_384_a.clone()),
                    record(11, "small-b", emb_384_b),
                ],
            )
            .await
            .unwrap();

        let mut hashes_384 = wi_repo
            .list_hashes_for_dimension(&scope, 384)
            .await
            .unwrap();
        hashes_384.sort();
        assert_eq!(hashes_384, vec![10, 11]);
        assert!(
            wi_repo
                .list_hashes_for_dimension(&scope, 1024)
                .await
                .unwrap()
                .is_empty()
        );

        // Insert 1024-dim vector under the same scope; each dimension returns strictly its own hashes.
        wi_repo
            .upsert(&scope, vec![record(20, "large-a", emb_1024.clone())])
            .await
            .unwrap();

        let mut hashes_384 = wi_repo
            .list_hashes_for_dimension(&scope, 384)
            .await
            .unwrap();
        hashes_384.sort();
        assert_eq!(hashes_384, vec![10, 11]);
        assert_eq!(
            wi_repo
                .list_hashes_for_dimension(&scope, 1024)
                .await
                .unwrap(),
            vec![20]
        );

        // Standalone RedbVectorRepository delegates dimension-scoped hash listing too.
        let standalone = RedbVectorRepository::new(temp.path().join("standalone.redb"));
        standalone
            .upsert(&scope, vec![record(30, "standalone-384", emb_384_a)])
            .await
            .unwrap();
        assert_eq!(
            standalone
                .list_hashes_for_dimension(&scope, 384)
                .await
                .unwrap(),
            vec![30]
        );
        assert!(
            standalone
                .list_hashes_for_dimension(&scope, 1024)
                .await
                .unwrap()
                .is_empty()
        );
        standalone
            .upsert(&scope, vec![record(31, "standalone-1024", emb_1024)])
            .await
            .unwrap();
        assert_eq!(
            standalone
                .list_hashes_for_dimension(&scope, 384)
                .await
                .unwrap(),
            vec![30]
        );
        assert_eq!(
            standalone
                .list_hashes_for_dimension(&scope, 1024)
                .await
                .unwrap(),
            vec![31]
        );
    }

    #[tokio::test]
    async fn maintenance_releases_live_handle_so_replaced_redb_file_is_visible_immediately() {
        let temp = tempfile::tempdir().unwrap();
        let live_path = temp.path().join("vectors-v2.redb");
        let incoming_path = temp.path().join("incoming-vectors-v2.redb");

        let scope = VectorScope {
            collection_id: "collection-sync".to_string(),
            source: "local".to_string(),
            profile: "bge-small".to_string(),
        };
        let emb_old = vec![1.0, 0.0, 0.0];
        let emb_new = vec![0.0, 1.0, 0.0];

        // 1. Seed live store with old vector and keep live handle open.
        let live_store = Arc::new(RedbVectorStore::new(live_path.clone()));
        let live_repo = live_store.namespaced("st_vectors");
        live_repo
            .upsert(&scope, vec![record(100, "old-vector", emb_old)])
            .await
            .unwrap();
        assert_eq!(live_repo.list_hashes(&scope).await.unwrap(), vec![100]);

        // 2. Prepare a separate incoming redb file (simulating TT-Sync Pull).
        {
            let incoming_store = Arc::new(RedbVectorStore::new(incoming_path.clone()));
            let incoming_repo = incoming_store.namespaced("st_vectors");
            incoming_repo
                .upsert(&scope, vec![record(200, "pulled-vector", emb_new)])
                .await
                .unwrap();
        }

        // 3. Acquire sync maintenance guard: closes live redb handle cleanly.
        let guard = live_store.prepare_sync_maintenance(true).await.unwrap();
        // Conflicting non-blocking maintenance fails fast while held.
        assert!(live_store.prepare_sync_maintenance(true).await.is_err());

        // Atomic file replacement (as performed by sync_fs::write_file_atomic).
        std::fs::rename(&incoming_path, &live_path).unwrap();
        drop(guard);

        // 4. Subsequent query transparently reopens the replaced file and sees pulled vectors.
        assert_eq!(live_repo.list_hashes(&scope).await.unwrap(), vec![200]);
    }

    #[tokio::test]
    async fn non_blocking_sync_maintenance_fails_fast_while_reader_active() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(RedbVectorStore::new(temp.path().join("vectors-v2.redb")));
        let repo = store.namespaced("st_vectors");
        let scope = VectorScope {
            collection_id: "busy-check".to_string(),
            source: "local".to_string(),
            profile: "bge-small".to_string(),
        };

        repo.upsert(&scope, vec![record(1, "active", vec![1.0, 0.0])])
            .await
            .unwrap();
        assert!(store.database.lock().await.is_some());

        // Hold an active reader guard simulating an in-flight query/upsert.
        let read_guard = store.maintenance.clone().read_owned().await;

        let sync_err = store
            .prepare_sync_maintenance(true)
            .await
            .expect_err("non-blocking sync maintenance must fail fast while reader is active");
        assert!(
            sync_err.to_string().contains("busy"),
            "expected busy error, got: {sync_err}"
        );
        let non_blocking_err = store
            .prepare_maintenance(true, true)
            .await
            .expect_err("non-blocking maintenance must fail fast while reader is active");
        assert!(
            non_blocking_err.to_string().contains("busy"),
            "expected busy error, got: {non_blocking_err}"
        );
        // Failed maintenance must leave the live database handle untouched.
        assert!(store.database.lock().await.is_some());

        // Once the active reader finishes, non-blocking sync maintenance succeeds and drops handle.
        drop(read_guard);
        let write_guard = store.prepare_sync_maintenance(true).await.unwrap();
        assert!(store.database.lock().await.is_none());
        drop(write_guard);
    }

    #[tokio::test]
    async fn blocking_maintenance_waits_for_active_reader_then_releases_database_handle() {
        use std::time::Duration;
        use tokio::sync::oneshot;

        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(RedbVectorStore::new(temp.path().join("vectors-v2.redb")));
        let repo = store.namespaced("st_vectors");
        let scope = VectorScope {
            collection_id: "blocking-wait".to_string(),
            source: "local".to_string(),
            profile: "bge-small".to_string(),
        };

        repo.upsert(&scope, vec![record(10, "seed", vec![1.0, 0.0])])
            .await
            .unwrap();
        assert!(store.database.lock().await.is_some());

        let read_guard = store.maintenance.clone().read_owned().await;
        let (started_tx, started_rx) = oneshot::channel();
        let (acquired_tx, mut acquired_rx) = oneshot::channel();
        let store_for_task = Arc::clone(&store);

        let handle = tokio::spawn(async move {
            let _ = started_tx.send(());
            let guard = store_for_task.prepare_maintenance(true, false).await;
            let _ = acquired_tx.send(guard);
        });

        started_rx.await.unwrap();
        // Blocking maintenance must stay parked until the active reader drops.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut acquired_rx)
                .await
                .is_err(),
            "blocking maintenance must wait for active reader guard"
        );
        assert!(store.database.lock().await.is_some());

        // Releasing the reader lets blocking maintenance acquire the exclusive lock and close DB.
        drop(read_guard);
        let write_guard = tokio::time::timeout(Duration::from_secs(5), acquired_rx)
            .await
            .expect("blocking maintenance must acquire once reader drops")
            .expect("channel open")
            .expect("prepare_maintenance succeeds");
        handle.await.unwrap();

        assert!(store.database.lock().await.is_none());
        assert!(
            store.prepare_sync_maintenance(true).await.is_err(),
            "exclusive write lock must be held"
        );
        drop(write_guard);
    }

    #[tokio::test]
    async fn concurrent_query_and_upsert_wait_for_maintenance_and_observe_replaced_redb() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let live_path = temp.path().join("vectors-v2.redb");
        let incoming_path = temp.path().join("incoming-vectors-v2.redb");

        let scope = VectorScope {
            collection_id: "concurrent-replace".to_string(),
            source: "local".to_string(),
            profile: "bge-small".to_string(),
        };

        // 1. Seed live store with old vector 100.
        let live_store = Arc::new(RedbVectorStore::new(live_path.clone()));
        let live_repo = Arc::new(live_store.namespaced("st_vectors"));
        live_repo
            .upsert(&scope, vec![record(100, "old-data", vec![1.0, 0.0, 0.0])])
            .await
            .unwrap();
        assert_eq!(live_repo.list_hashes(&scope).await.unwrap(), vec![100]);

        // 2. Build incoming replacement file containing vector 200.
        {
            let incoming_store = Arc::new(RedbVectorStore::new(incoming_path.clone()));
            let incoming_repo = incoming_store.namespaced("st_vectors");
            incoming_repo
                .upsert(
                    &scope,
                    vec![record(200, "replaced-data", vec![0.0, 1.0, 0.0])],
                )
                .await
                .unwrap();
        }

        // 3. Acquire exclusive maintenance guard and spawn concurrent query + upsert while held.
        let maint_guard = live_store.prepare_maintenance(true, false).await.unwrap();
        assert!(live_store.database.lock().await.is_none());

        let query_done = Arc::new(AtomicBool::new(false));
        let upsert_done = Arc::new(AtomicBool::new(false));

        let query_repo = Arc::clone(&live_repo);
        let query_scope = scope.clone();
        let query_flag = Arc::clone(&query_done);
        let query_task = tokio::spawn(async move {
            let hits = query_repo
                .query(&query_scope, vec![0.0, 1.0, 0.0], 5)
                .await
                .unwrap();
            query_flag.store(true, AtomicOrdering::SeqCst);
            hits
        });

        let upsert_repo = Arc::clone(&live_repo);
        let upsert_scope = scope.clone();
        let upsert_flag = Arc::clone(&upsert_done);
        let upsert_task = tokio::spawn(async move {
            upsert_repo
                .upsert(
                    &upsert_scope,
                    vec![record(300, "post-replace-write", vec![0.0, 0.0, 1.0])],
                )
                .await
                .unwrap();
            upsert_flag.store(true, AtomicOrdering::SeqCst);
        });

        // Both operations must remain blocked while the exclusive maintenance guard is held.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !query_done.load(AtomicOrdering::SeqCst),
            "query must block while maintenance guard is held"
        );
        assert!(
            !upsert_done.load(AtomicOrdering::SeqCst),
            "upsert must block while maintenance guard is held"
        );

        // 4. Atomically replace the `.redb` file under maintenance and release the guard.
        std::fs::rename(&incoming_path, &live_path).unwrap();
        drop(maint_guard);

        let (query_res, upsert_res) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(query_task, upsert_task)
        })
        .await
        .expect("blocked query and upsert must resume after maintenance drops");

        let hits = query_res.unwrap();
        upsert_res.unwrap();

        // Query transparently reopened the replaced file: sees new vector 200 and never stale 100.
        assert!(
            hits.iter().any(|m| m.metadata.hash == 200),
            "expected replaced vector 200 in query hits: {hits:?}"
        );
        assert!(
            !hits.iter().any(|m| m.metadata.hash == 100),
            "stale pre-replacement vector 100 must not be observed: {hits:?}"
        );

        // Upsert wrote to the replaced `.redb` file rather than an unlinked inode.
        let mut hashes = live_repo.list_hashes(&scope).await.unwrap();
        hashes.sort();
        assert_eq!(hashes, vec![200, 300]);

        drop(live_repo);
        drop(live_store);
        let reopened = Arc::new(RedbVectorStore::new(live_path)).namespaced("st_vectors");
        let mut persisted = reopened.list_hashes(&scope).await.unwrap();
        persisted.sort();
        assert_eq!(persisted, vec![200, 300]);
    }

    #[tokio::test]
    async fn cancelled_maintenance_keeps_exclusive_lock_until_blocking_close_completes() {
        use std::future::Future;
        use std::task::{Context, Waker};
        use std::time::Duration;
        use tokio::sync::oneshot;

        let temp = tempfile::tempdir().expect("create temp dir");
        let store = Arc::new(RedbVectorStore::new(temp.path().join("vectors-v2.redb")));
        let repo = store.namespaced("st_vectors");
        let scope = VectorScope {
            collection_id: "cancel-safety-close".to_string(),
            source: "local".to_string(),
            profile: "bge-small".to_string(),
        };

        repo.upsert(&scope, vec![record(42, "seeded-vector", vec![1.0, 0.0])])
            .await
            .expect("seed vector record");
        assert!(store.database.lock().await.is_some());

        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (closed_tx, closed_rx) = oneshot::channel();

        // Cancel after `take()` while the real `redb::Database` is still open inside `spawn_blocking`.
        {
            let mut cancelable = Box::pin(store.prepare_maintenance_inner(false, move |db| {
                started_tx.send(()).expect("signal close started");
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("receive close release");
                drop(db);
                closed_tx.send(()).expect("signal close completed");
            }));

            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    biased;
                    res = started_rx => res.expect("started channel open"),
                    res = &mut cancelable => {
                        panic!("prepare_maintenance_inner unexpectedly completed before release: {res:?}");
                    }
                }
            })
            .await
            .expect("blocking close task must start promptly");
            // Dropping `cancelable` here simulates `tokio::select!` cancellation mid-close.
        }

        // While `drop(db)` is still blocked, the exclusive maintenance lock MUST remain held.
        assert!(store.database.lock().await.is_none());
        assert!(store.maintenance.try_read().is_err());
        assert!(store.maintenance.try_write().is_err());

        let busy_maint = store
            .prepare_maintenance(true, true)
            .await
            .expect_err("non-blocking maintenance must fail with busy while close is in-flight");
        assert!(
            matches!(busy_maint, DomainError::InvalidData(_))
                && busy_maint.to_string().contains("busy"),
            "expected busy InvalidData error, got: {busy_maint}"
        );

        let busy_sync = store
            .prepare_sync_maintenance(true)
            .await
            .expect_err("sync maintenance must fail with busy while close is in-flight");
        assert!(
            matches!(busy_sync, DomainError::InvalidData(_))
                && busy_sync.to_string().contains("busy"),
            "expected busy InvalidData error, got: {busy_sync}"
        );

        let mut noop_cx = Context::from_waker(Waker::noop());
        let mut waiting_maint = Box::pin(store.prepare_maintenance(true, false));
        assert!(
            waiting_maint.as_mut().poll(&mut noop_cx).is_pending(),
            "blocking maintenance must stay pending until cancelled close completes"
        );

        let mut waiting_read = Box::pin(repo.list_hashes(&scope));
        assert!(
            waiting_read.as_mut().poll(&mut noop_cx).is_pending(),
            "vector read must stay pending and must not reopen still-closing redb"
        );

        // Release the blocking close task and wait until `redb::Database` has finished dropping.
        release_tx.send(()).expect("release close task");
        tokio::time::timeout(Duration::from_secs(5), closed_rx)
            .await
            .expect("blocking close task must finish")
            .expect("closed channel open");

        // Waiting maintenance acquires cleanly once the cancelled close releases the lock.
        let next_guard = tokio::time::timeout(Duration::from_secs(5), waiting_maint)
            .await
            .expect("waiting maintenance must acquire after cancelled close completes")
            .expect("waiting maintenance succeeds");
        assert!(store.database.lock().await.is_none());
        drop(next_guard);

        // Waiting vector read now reopens `vectors-v2.redb` cleanly and observes the seeded hash.
        let hashes = tokio::time::timeout(Duration::from_secs(5), waiting_read)
            .await
            .expect("waiting vector read must complete after maintenance drops")
            .expect("list_hashes succeeds after reopen");
        assert_eq!(hashes, vec![42]);
        assert!(store.database.lock().await.is_some());
    }

    #[tokio::test]
    async fn cancelled_maintenance_before_lock_acquisition_preserves_live_database_handle() {
        use std::future::Future;
        use std::task::{Context, Waker};

        let temp = tempfile::tempdir().expect("create temp dir");
        let store = Arc::new(RedbVectorStore::new(temp.path().join("vectors-v2.redb")));
        let repo = store.namespaced("st_vectors");
        let scope = VectorScope {
            collection_id: "cancel-before-lock".to_string(),
            source: "local".to_string(),
            profile: "bge-small".to_string(),
        };

        repo.upsert(&scope, vec![record(7, "active-vector", vec![1.0, 0.0])])
            .await
            .expect("seed vector record");
        assert!(store.database.lock().await.is_some());

        let read_guard = store.maintenance.clone().read_owned().await;

        {
            let mut pending_maint = Box::pin(store.prepare_maintenance(true, false));
            let mut noop_cx = Context::from_waker(Waker::noop());
            assert!(
                pending_maint.as_mut().poll(&mut noop_cx).is_pending(),
                "blocking maintenance must wait while read guard is held"
            );
            // Drop (cancel) before lock acquisition.
        }

        // Live DB handle must remain untouched while reader is still active.
        assert!(store.database.lock().await.is_some());

        // Dropping the reader must leave the maintenance lock unwedged.
        drop(read_guard);
        let guard = store
            .prepare_maintenance(true, true)
            .await
            .expect("maintenance lock must not be wedged after cancelling blocked waiter");
        assert!(store.database.lock().await.is_none());
        drop(guard);

        assert_eq!(repo.list_hashes(&scope).await.unwrap(), vec![7]);
    }
}
