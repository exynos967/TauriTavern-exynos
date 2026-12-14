use async_trait::async_trait;
use serde_json::Value;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::fs;
use tokio::sync::RwLock;

use crate::file_system::write_json_file;
use tt_domain::errors::DomainError;
use tt_domain::models::secret::{SecretEntry, SecretKeys, Secrets};
use tt_ports::repositories::secret_repository::SecretRepository;

pub struct FileSecretRepository {
    secrets_file: PathBuf,
    cache: Arc<RwLock<Option<Secrets>>>,
}

impl FileSecretRepository {
    pub fn new(secrets_file: PathBuf) -> Self {
        tracing::debug!(
            "Secret repository initialized with secrets file: {:?}",
            secrets_file
        );

        Self {
            secrets_file,
            cache: Arc::new(RwLock::new(None)),
        }
    }

    async fn ensure_parent_dir(&self) -> Result<(), DomainError> {
        if let Some(parent) = self.secrets_file.parent() {
            fs::create_dir_all(parent).await.map_err(|e| {
                tracing::error!("Failed to create parent directory for secrets file: {}", e);
                DomainError::InternalError(format!("Failed to create directory: {}", e))
            })?;
        }
        Ok(())
    }

    async fn save_locked(
        &self,
        cache: &mut Option<Secrets>,
        secrets: &Secrets,
    ) -> Result<(), DomainError> {
        self.ensure_parent_dir().await?;
        write_json_file(&self.secrets_file, secrets).await?;
        *cache = Some(secrets.clone());
        Ok(())
    }

    async fn load_locked(&self, cache: &mut Option<Secrets>) -> Result<Secrets, DomainError> {
        if let Some(secrets) = cache.as_ref() {
            return Ok(secrets.clone());
        }

        let bytes = match fs::read(&self.secrets_file).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                tracing::info!("Creating secrets file: {:?}", self.secrets_file);
                let empty_secrets = Secrets::new();
                self.save_locked(cache, &empty_secrets).await?;
                return Ok(empty_secrets);
            }
            Err(error) => {
                tracing::error!(
                    target: tt_contracts::observability::USER_VISIBLE_ERROR,
                    "Failed to read secrets file {:?}: {}",
                    self.secrets_file,
                    error
                );
                return Err(DomainError::InternalError(format!(
                    "Failed to read secrets file {:?}: {}",
                    self.secrets_file, error
                )));
            }
        };

        let raw: Value = serde_json::from_slice(&bytes).map_err(|error| {
            tracing::error!(
                target: tt_contracts::observability::USER_VISIBLE_ERROR,
                "Failed to parse secrets file {:?}: {}",
                self.secrets_file,
                error
            );
            DomainError::InvalidData(format!(
                "Invalid secrets JSON in {:?}: {}",
                self.secrets_file, error
            ))
        })?;

        let (secrets, migrated) = Self::deserialize_compat(raw)?;

        if migrated {
            self.save_locked(cache, &secrets).await?;
        } else {
            *cache = Some(secrets.clone());
        }

        Ok(secrets)
    }
}

#[async_trait]
impl SecretRepository for FileSecretRepository {
    async fn save(&self, secrets: &Secrets) -> Result<(), DomainError> {
        let mut cache = self.cache.write().await;
        self.save_locked(&mut cache, secrets).await
    }

    async fn load(&self) -> Result<Secrets, DomainError> {
        {
            let cache = self.cache.read().await;
            if let Some(secrets) = cache.as_ref() {
                return Ok(secrets.clone());
            }
        }

        let mut cache = self.cache.write().await;
        self.load_locked(&mut cache).await
    }

    async fn clear_cache(&self) -> Result<(), DomainError> {
        let mut cache = self.cache.write().await;
        *cache = None;
        Ok(())
    }

    async fn write_secret(
        &self,
        key: &str,
        value: &str,
        label: &str,
    ) -> Result<String, DomainError> {
        let mut cache = self.cache.write().await;
        let mut secrets = self.load_locked(&mut cache).await?;
        let id = secrets.write_secret(key.to_string(), value.to_string(), label.to_string());
        self.save_locked(&mut cache, &secrets).await?;
        Ok(id)
    }

    async fn read_secret(
        &self,
        key: &str,
        id: Option<&str>,
    ) -> Result<Option<String>, DomainError> {
        let secrets = self.load().await?;
        Ok(secrets.read_secret(key, id))
    }

    async fn delete_secret(&self, key: &str, id: Option<&str>) -> Result<(), DomainError> {
        let mut cache = self.cache.write().await;
        let mut secrets = self.load_locked(&mut cache).await?;
        if secrets.delete_secret(key, id) {
            self.save_locked(&mut cache, &secrets).await?;
        }
        Ok(())
    }

    async fn rotate_secret(&self, key: &str, id: &str) -> Result<(), DomainError> {
        let mut cache = self.cache.write().await;
        let mut secrets = self.load_locked(&mut cache).await?;
        if secrets.rotate_secret(key, id) {
            self.save_locked(&mut cache, &secrets).await?;
        }
        Ok(())
    }

    async fn rename_secret(&self, key: &str, id: &str, label: &str) -> Result<(), DomainError> {
        let mut cache = self.cache.write().await;
        let mut secrets = self.load_locked(&mut cache).await?;
        if secrets.rename_secret(key, id, label.to_string()) {
            self.save_locked(&mut cache, &secrets).await?;
        }
        Ok(())
    }
}

impl FileSecretRepository {
    fn deserialize_compat(raw: Value) -> Result<(Secrets, bool), DomainError> {
        let mut secrets = Secrets::new();
        let mut migrated = false;

        let Value::Object(entries) = raw else {
            return Err(DomainError::InvalidData(
                "Invalid secrets JSON: root must be a JSON object".to_string(),
            ));
        };

        for (key, value) in entries {
            if key == SecretKeys::MIGRATED {
                continue;
            }

            match value {
                Value::Array(array) => {
                    let mut normalized = Vec::new();
                    for item in array {
                        if let Ok(entry) = serde_json::from_value::<SecretEntry>(item) {
                            normalized.push(entry);
                        }
                    }

                    if !normalized.is_empty() {
                        Secrets::normalize_entries(&mut normalized);
                        secrets.secrets.insert(key, normalized);
                    }
                }
                Value::String(legacy) if !legacy.trim().is_empty() => {
                    secrets.write_secret(key.clone(), legacy, key);
                    migrated = true;
                }
                _ => {}
            }
        }

        Ok((secrets, migrated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Barrier;

    #[tokio::test]
    async fn load_fails_fast_on_corrupted_secrets_without_overwriting_disk() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let path = temp.path().join("secrets.json");
        let corrupted = "{not valid json";
        tokio::fs::write(&path, corrupted)
            .await
            .expect("write corrupted secrets");

        let repo = FileSecretRepository::new(path.clone());
        let err = repo.load().await.expect_err("corrupted secrets must fail");
        assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

        let write_err = repo
            .write_secret("api_key_openai", "sk-new", "default")
            .await
            .expect_err("write must not overwrite corrupted secrets");
        assert!(matches!(write_err, DomainError::InvalidData(_)));

        let disk = tokio::fs::read_to_string(&path).await.expect("read file");
        assert_eq!(disk, corrupted);
    }

    #[tokio::test]
    async fn concurrent_write_secret_preserves_all_entries() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = Arc::new(FileSecretRepository::new(temp.path().join("secrets.json")));
        let workers = 8;
        let barrier = Arc::new(Barrier::new(workers));

        let mut handles = Vec::with_capacity(workers);
        for index in 0..workers {
            let repo = Arc::clone(&repo);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                repo.write_secret(
                    &format!("api_key_provider_{index}"),
                    &format!("secret-value-{index}"),
                    "label",
                )
                .await
            }));
        }

        for handle in handles {
            handle.await.expect("join").expect("write secret");
        }

        repo.clear_cache().await.expect("clear cache");
        for index in 0..workers {
            let loaded = repo
                .read_secret(&format!("api_key_provider_{index}"), None)
                .await
                .expect("read secret");
            assert_eq!(
                loaded.as_deref(),
                Some(format!("secret-value-{index}").as_str())
            );
        }
    }
}
