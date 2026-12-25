use std::sync::Arc;

use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::extension_store::{EntryKind, ExtensionStoreNamespaceUsage, WriteOperation};
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::extension_store_repository::ExtensionStoreRepository;

use crate::errors::ApplicationError;

pub struct ExtensionStoreService {
    repository: Arc<dyn ExtensionStoreRepository>,
}

fn resolve_table(table: Option<&str>) -> &str {
    table
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("main")
}

impl ExtensionStoreService {
    pub fn new(repository: Arc<dyn ExtensionStoreRepository>) -> Self {
        Self { repository }
    }

    pub async fn list_namespaces(
        &self,
    ) -> Result<Vec<ExtensionStoreNamespaceUsage>, ApplicationError> {
        Ok(self.repository.list_namespaces().await?)
    }

    pub async fn delete_namespace(&self, namespace: &str) -> Result<bool, ApplicationError> {
        Ok(self.repository.delete_namespace(namespace).await?)
    }

    pub async fn open_entry(
        &self,
        namespace: &str,
        table: Option<&str>,
        key: &str,
        kind: EntryKind,
    ) -> Result<Option<Box<dyn ByteReader>>, ApplicationError> {
        Ok(self
            .repository
            .open_entry(namespace, resolve_table(table), key, kind)
            .await?)
    }

    pub async fn write_entry(
        &self,
        namespace: &str,
        table: Option<&str>,
        key: &str,
        operation: WriteOperation,
        bytes: &[u8],
    ) -> Result<(), ApplicationError> {
        let CommitBegin {
            session_id,
            max_frame_bytes,
        } = self.begin_commit(namespace, table, key, operation).await?;
        let chunk_size = usize::try_from(max_frame_bytes).unwrap_or(usize::MAX);
        if chunk_size == 0 {
            if let Err(abort_error) = self.abort_commit(&session_id).await {
                tracing::warn!(%abort_error, "Failed to abort extension store write");
            }
            return Err(ApplicationError::InternalError(
                "Invalid extension store commit frame limit".to_string(),
            ));
        }
        let mut offset = 0;
        for frame in bytes.chunks(chunk_size) {
            match self.append_commit(&session_id, offset, frame).await {
                Ok(accepted) => offset = accepted,
                Err(error) => {
                    if let Err(abort_error) = self.abort_commit(&session_id).await {
                        tracing::warn!(%abort_error, "Failed to abort extension store write");
                    }
                    return Err(error);
                }
            }
        }
        self.finish_commit(&session_id, offset).await
    }

    pub async fn begin_commit(
        &self,
        namespace: &str,
        table: Option<&str>,
        key: &str,
        operation: WriteOperation,
    ) -> Result<CommitBegin, ApplicationError> {
        Ok(self
            .repository
            .begin_commit(namespace, resolve_table(table), key, operation)
            .await?)
    }

    pub async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, ApplicationError> {
        Ok(self
            .repository
            .append_commit(session_id, offset, bytes)
            .await?)
    }

    pub async fn finish_commit(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<(), ApplicationError> {
        Ok(self
            .repository
            .finish_commit(session_id, expected_size)
            .await?)
    }

    pub async fn abort_commit(&self, session_id: &str) -> Result<(), ApplicationError> {
        Ok(self.repository.abort_commit(session_id).await?)
    }

    pub async fn rename_json_key(
        &self,
        namespace: &str,
        table: Option<&str>,
        key: &str,
        new_key: &str,
    ) -> Result<(), ApplicationError> {
        Ok(self
            .repository
            .rename_json_key(namespace, resolve_table(table), key, new_key)
            .await?)
    }

    pub async fn delete_entry(
        &self,
        namespace: &str,
        table: Option<&str>,
        key: &str,
        kind: EntryKind,
    ) -> Result<(), ApplicationError> {
        Ok(self
            .repository
            .delete_entry(namespace, resolve_table(table), key, kind)
            .await?)
    }

    pub async fn list_keys(
        &self,
        namespace: &str,
        table: Option<&str>,
        kind: EntryKind,
    ) -> Result<Vec<String>, ApplicationError> {
        Ok(self
            .repository
            .list_keys(namespace, resolve_table(table), kind)
            .await?)
    }

    pub async fn list_tables(&self, namespace: &str) -> Result<Vec<String>, ApplicationError> {
        Ok(self.repository.list_tables(namespace).await?)
    }

    pub async fn delete_table(&self, namespace: &str, table: &str) -> Result<(), ApplicationError> {
        Ok(self.repository.delete_table(namespace, table).await?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use tt_domain::errors::DomainError;

    use super::*;

    #[derive(Default)]
    struct RecordedState {
        begins: Vec<(String, String, String, EntryKind)>,
        appends: Vec<(String, u64, Vec<u8>)>,
        finishes: Vec<(String, u64)>,
        aborts: Vec<String>,
    }

    struct StubExtensionStoreRepository {
        max_frame_bytes: u64,
        fail_append_at: Option<u64>,
        state: Mutex<RecordedState>,
    }

    impl StubExtensionStoreRepository {
        fn new(max_frame_bytes: u64, fail_append_at: Option<u64>) -> Self {
            Self {
                max_frame_bytes,
                fail_append_at,
                state: Mutex::new(RecordedState::default()),
            }
        }
    }

    #[async_trait]
    impl ExtensionStoreRepository for StubExtensionStoreRepository {
        async fn list_namespaces(&self) -> Result<Vec<ExtensionStoreNamespaceUsage>, DomainError> {
            Ok(Vec::new())
        }

        async fn delete_namespace(&self, _namespace: &str) -> Result<bool, DomainError> {
            Ok(false)
        }

        async fn open_entry(
            &self,
            _namespace: &str,
            _table: &str,
            _key: &str,
            _kind: EntryKind,
        ) -> Result<Option<Box<dyn ByteReader>>, DomainError> {
            Ok(None)
        }

        async fn begin_commit(
            &self,
            namespace: &str,
            table: &str,
            key: &str,
            operation: WriteOperation,
        ) -> Result<CommitBegin, DomainError> {
            self.state.lock().unwrap().begins.push((
                namespace.to_string(),
                table.to_string(),
                key.to_string(),
                operation.kind(),
            ));
            Ok(CommitBegin {
                session_id: "sess-1".to_string(),
                max_frame_bytes: self.max_frame_bytes,
            })
        }

        async fn append_commit(
            &self,
            session_id: &str,
            offset: u64,
            bytes: &[u8],
        ) -> Result<u64, DomainError> {
            if self.fail_append_at == Some(offset) {
                return Err(DomainError::InternalError("append failed".to_string()));
            }
            self.state.lock().unwrap().appends.push((
                session_id.to_string(),
                offset,
                bytes.to_vec(),
            ));
            Ok(offset + bytes.len() as u64)
        }

        async fn finish_commit(
            &self,
            session_id: &str,
            expected_size: u64,
        ) -> Result<(), DomainError> {
            self.state
                .lock()
                .unwrap()
                .finishes
                .push((session_id.to_string(), expected_size));
            Ok(())
        }

        async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError> {
            self.state
                .lock()
                .unwrap()
                .aborts
                .push(session_id.to_string());
            Ok(())
        }

        async fn rename_json_key(
            &self,
            _namespace: &str,
            _table: &str,
            _key: &str,
            _new_key: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }

        async fn delete_entry(
            &self,
            _namespace: &str,
            _table: &str,
            _key: &str,
            _kind: EntryKind,
        ) -> Result<(), DomainError> {
            Ok(())
        }

        async fn list_keys(
            &self,
            _namespace: &str,
            _table: &str,
            _kind: EntryKind,
        ) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }

        async fn list_tables(&self, _namespace: &str) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }

        async fn delete_table(&self, _namespace: &str, _table: &str) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn extension_store_write_entry_commits_empty_payload_without_appending() {
        let repo = Arc::new(StubExtensionStoreRepository::new(4, None));
        let service = ExtensionStoreService::new(repo.clone());

        service
            .write_entry("ns", Some("   "), "empty.bin", WriteOperation::SetBlob, &[])
            .await
            .unwrap();

        let recorded = repo.state.lock().unwrap();
        assert_eq!(recorded.begins.len(), 1);
        assert_eq!(recorded.begins[0].1, "main");
        assert!(recorded.appends.is_empty());
        assert_eq!(recorded.finishes, vec![("sess-1".to_string(), 0)]);
        assert!(recorded.aborts.is_empty());
    }

    #[tokio::test]
    async fn extension_store_write_entry_chunks_payload_and_finishes() {
        let repo = Arc::new(StubExtensionStoreRepository::new(4, None));
        let service = ExtensionStoreService::new(repo.clone());

        service
            .write_entry(
                "ns",
                Some("custom"),
                "state",
                WriteOperation::SetJson,
                b"0123456789",
            )
            .await
            .unwrap();

        let recorded = repo.state.lock().unwrap();
        assert_eq!(recorded.begins[0].1, "custom");
        assert_eq!(
            recorded.appends,
            vec![
                ("sess-1".to_string(), 0, b"0123".to_vec()),
                ("sess-1".to_string(), 4, b"4567".to_vec()),
                ("sess-1".to_string(), 8, b"89".to_vec()),
            ]
        );
        assert_eq!(recorded.finishes, vec![("sess-1".to_string(), 10)]);
        assert!(recorded.aborts.is_empty());
    }

    #[tokio::test]
    async fn extension_store_write_entry_aborts_when_append_fails() {
        let repo = Arc::new(StubExtensionStoreRepository::new(4, Some(4)));
        let service = ExtensionStoreService::new(repo.clone());

        let err = service
            .write_entry("ns", None, "state", WriteOperation::UpdateJson, b"01234567")
            .await
            .unwrap_err();
        assert!(matches!(err, ApplicationError::InternalError(_)));

        let recorded = repo.state.lock().unwrap();
        assert_eq!(
            recorded.appends,
            vec![("sess-1".to_string(), 0, b"0123".to_vec())]
        );
        assert!(recorded.finishes.is_empty());
        assert_eq!(recorded.aborts, vec!["sess-1".to_string()]);
    }

    #[tokio::test]
    async fn extension_store_write_entry_rejects_zero_frame_limit_and_aborts() {
        let repo = Arc::new(StubExtensionStoreRepository::new(0, None));
        let service = ExtensionStoreService::new(repo.clone());

        let err = service
            .write_entry("ns", None, "state", WriteOperation::SetJson, b"{}")
            .await
            .unwrap_err();
        assert!(matches!(err, ApplicationError::InternalError(_)));

        let recorded = repo.state.lock().unwrap();
        assert!(recorded.appends.is_empty());
        assert!(recorded.finishes.is_empty());
        assert_eq!(recorded.aborts, vec!["sess-1".to_string()]);
    }
}
