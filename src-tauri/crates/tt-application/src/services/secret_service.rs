use std::sync::Arc;

use crate::dto::secret_dto::{
    AllSecretsDto, FindSecretResponseDto, SecretSettingsDto, SecretStateDto, SecretStateItemDto,
};
use crate::errors::ApplicationError;
use tt_domain::models::secret::SecretKeys;
use tt_ports::repositories::secret_repository::SecretRepository;

pub struct SecretService {
    secret_repository: Arc<dyn SecretRepository>,
    allow_keys_exposure: bool,
}

impl SecretService {
    pub fn new(secret_repository: Arc<dyn SecretRepository>, allow_keys_exposure: bool) -> Self {
        Self {
            secret_repository,
            allow_keys_exposure,
        }
    }

    pub fn read_settings(&self) -> SecretSettingsDto {
        SecretSettingsDto {
            allow_keys_exposure: self.allow_keys_exposure,
        }
    }

    /// 写入密钥并返回新密钥 ID
    pub async fn write_secret(
        &self,
        key: &str,
        value: &str,
        label: Option<&str>,
    ) -> Result<String, ApplicationError> {
        tracing::info!("Writing secret: {}", key);

        let id = self
            .secret_repository
            .write_secret(key, value, label.unwrap_or("Unlabeled"))
            .await?;
        Ok(id)
    }

    /// 读取密钥状态
    pub async fn read_secret_state(&self) -> Result<SecretStateDto, ApplicationError> {
        tracing::info!("Reading secret state");
        let secrets = self.secret_repository.load().await?;
        let mut states = SecretKeys::known_keys()
            .iter()
            .map(|key| ((*key).to_string(), None))
            .collect::<std::collections::HashMap<String, Option<Vec<SecretStateItemDto>>>>();

        for (key, entries) in secrets.secrets {
            if key == SecretKeys::MIGRATED {
                continue;
            }

            if entries.is_empty() {
                states.insert(key, None);
                continue;
            }

            let can_expose = self.allow_keys_exposure
                || SecretKeys::get_exportable_keys().contains(&key.as_str());
            let items = entries
                .into_iter()
                .map(|entry| SecretStateItemDto {
                    id: entry.id,
                    value: Self::mask_secret_value(&entry.value, can_expose),
                    label: entry.label,
                    active: entry.active,
                })
                .collect::<Vec<_>>();

            states.insert(key, Some(items));
        }

        Ok(SecretStateDto { states })
    }

    /// 查看所有密钥
    pub async fn view_secrets(&self) -> Result<AllSecretsDto, ApplicationError> {
        tracing::info!("Viewing all secrets");

        if !self.allow_keys_exposure {
            return Err(ApplicationError::PermissionDenied(
                "Keys exposure not allowed".to_string(),
            ));
        }

        let secrets = self.secret_repository.load().await?;
        Ok(AllSecretsDto {
            secrets: secrets.active_secret_values(),
        })
    }

    /// 查找特定密钥
    pub async fn find_secret(
        &self,
        key: &str,
        id: Option<&str>,
    ) -> Result<FindSecretResponseDto, ApplicationError> {
        tracing::info!("Finding secret: {}", key);

        if !self.allow_keys_exposure && !SecretKeys::get_exportable_keys().contains(&key) {
            return Err(ApplicationError::PermissionDenied(
                "Keys exposure not allowed".to_string(),
            ));
        }

        let secret = self.secret_repository.read_secret(key, id).await?;

        match secret {
            Some(value) if !value.is_empty() => Ok(FindSecretResponseDto { value }),
            _ => Err(ApplicationError::NotFound(format!(
                "Secret not found: {}",
                key
            ))),
        }
    }

    pub async fn delete_secret(&self, key: &str, id: Option<&str>) -> Result<(), ApplicationError> {
        tracing::info!("Deleting secret: {}", key);
        self.secret_repository.delete_secret(key, id).await?;
        Ok(())
    }

    pub async fn rotate_secret(&self, key: &str, id: &str) -> Result<(), ApplicationError> {
        tracing::info!("Rotating secret: {}", key);
        self.secret_repository.rotate_secret(key, id).await?;
        Ok(())
    }

    pub async fn rename_secret(
        &self,
        key: &str,
        id: &str,
        label: &str,
    ) -> Result<(), ApplicationError> {
        tracing::info!("Renaming secret: {}", key);
        self.secret_repository.rename_secret(key, id, label).await?;
        Ok(())
    }

    fn mask_secret_value(value: &str, can_expose: bool) -> String {
        if can_expose {
            return value.to_string();
        }

        const THRESHOLD: usize = 10;
        const EXPOSED_SUFFIX: usize = 3;
        let chars = value.chars().collect::<Vec<_>>();
        if chars.len() <= THRESHOLD {
            return "*".repeat(THRESHOLD);
        }

        let suffix = chars[chars.len() - EXPOSED_SUFFIX..]
            .iter()
            .collect::<String>();
        format!("{}{}", "*".repeat(THRESHOLD - EXPOSED_SUFFIX), suffix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use tokio::sync::Mutex;
    use tt_domain::errors::DomainError;
    use tt_domain::models::secret::{SecretEntry, Secrets};

    struct InMemorySecretRepository {
        secrets: Mutex<Secrets>,
    }

    impl InMemorySecretRepository {
        fn new(secrets: Secrets) -> Self {
            Self {
                secrets: Mutex::new(secrets),
            }
        }
    }

    #[async_trait]
    impl SecretRepository for InMemorySecretRepository {
        async fn save(&self, secrets: &Secrets) -> Result<(), DomainError> {
            *self.secrets.lock().await = secrets.clone();
            Ok(())
        }

        async fn load(&self) -> Result<Secrets, DomainError> {
            Ok(self.secrets.lock().await.clone())
        }

        async fn write_secret(
            &self,
            key: &str,
            value: &str,
            label: &str,
        ) -> Result<String, DomainError> {
            Ok(self.secrets.lock().await.write_secret(
                key.to_string(),
                value.to_string(),
                label.to_string(),
            ))
        }

        async fn read_secret(
            &self,
            key: &str,
            id: Option<&str>,
        ) -> Result<Option<String>, DomainError> {
            Ok(self.secrets.lock().await.read_secret(key, id))
        }

        async fn delete_secret(&self, key: &str, id: Option<&str>) -> Result<(), DomainError> {
            self.secrets.lock().await.delete_secret(key, id);
            Ok(())
        }

        async fn rotate_secret(&self, key: &str, id: &str) -> Result<(), DomainError> {
            self.secrets.lock().await.rotate_secret(key, id);
            Ok(())
        }

        async fn rename_secret(&self, key: &str, id: &str, label: &str) -> Result<(), DomainError> {
            self.secrets
                .lock()
                .await
                .rename_secret(key, id, label.to_string());
            Ok(())
        }
    }

    #[tokio::test]
    async fn exposure_disabled_denies_view_and_non_exportable_find_but_allows_exportable_keys() {
        let mut seeded = Secrets::new();
        seeded.write_secret(
            SecretKeys::OPENAI.to_string(),
            "sk-live-secret-12345".to_string(),
            "openai".to_string(),
        );
        seeded.write_secret(
            "custom_private_key".to_string(),
            "custom-secret-value".to_string(),
            "custom".to_string(),
        );
        for key in SecretKeys::get_exportable_keys() {
            seeded.write_secret(
                (*key).to_string(),
                format!("https://{key}.example.test"),
                (*key).to_string(),
            );
        }

        let repo = Arc::new(InMemorySecretRepository::new(seeded));
        let restricted = SecretService::new(repo.clone(), false);

        assert!(matches!(
            restricted.view_secrets().await,
            Err(ApplicationError::PermissionDenied(_))
        ));
        assert!(matches!(
            restricted.find_secret(SecretKeys::OPENAI, None).await,
            Err(ApplicationError::PermissionDenied(_))
        ));
        assert!(matches!(
            restricted.find_secret("custom_private_key", None).await,
            Err(ApplicationError::PermissionDenied(_))
        ));

        for key in SecretKeys::get_exportable_keys() {
            let found = restricted
                .find_secret(key, None)
                .await
                .unwrap_or_else(|err| panic!("exportable key {key} should be allowed: {err}"));
            assert_eq!(found.value, format!("https://{key}.example.test"));
        }

        let exposed = SecretService::new(repo, true);
        let all = exposed
            .view_secrets()
            .await
            .expect("exposure enabled allows view_secrets");
        assert_eq!(
            all.secrets.get(SecretKeys::OPENAI).map(String::as_str),
            Some("sk-live-secret-12345")
        );
        let openai = exposed
            .find_secret(SecretKeys::OPENAI, None)
            .await
            .expect("exposure enabled allows find_secret");
        assert_eq!(openai.value, "sk-live-secret-12345");
    }

    #[tokio::test]
    async fn read_secret_state_skips_migrated_maps_empty_populates_known_keys_and_masks() {
        let mut seeded = Secrets::new();
        seeded.secrets.insert(
            SecretKeys::MIGRATED.to_string(),
            vec![SecretEntry::new("true".to_string(), "migrated".to_string())],
        );
        seeded
            .secrets
            .insert(SecretKeys::CLAUDE.to_string(), Vec::new());
        seeded.write_secret(
            SecretKeys::OPENAI.to_string(),
            "sk-1234567890xyz".to_string(),
            "Primary".to_string(),
        );
        seeded.write_secret(
            SecretKeys::LIBRE_URL.to_string(),
            "https://libre.internal.local:5000".to_string(),
            "Libre".to_string(),
        );

        let repo = Arc::new(InMemorySecretRepository::new(seeded));

        let restricted = SecretService::new(repo.clone(), false);
        let masked_state = restricted
            .read_secret_state()
            .await
            .expect("read secret state with exposure disabled");

        assert!(
            !masked_state.states.contains_key(SecretKeys::MIGRATED),
            "_migrated marker must be excluded from secret state"
        );
        assert!(
            matches!(masked_state.states.get(SecretKeys::CLAUDE), Some(None)),
            "empty secret entry list must map to None"
        );
        for known in SecretKeys::known_keys() {
            assert!(
                masked_state.states.contains_key(*known),
                "known key {known} must be present in secret state"
            );
            if *known != SecretKeys::OPENAI && *known != SecretKeys::LIBRE_URL {
                assert!(
                    matches!(masked_state.states.get(*known), Some(None)),
                    "unpopulated known key {known} must map to None"
                );
            }
        }

        let openai_items = masked_state
            .states
            .get(SecretKeys::OPENAI)
            .and_then(Option::as_ref)
            .expect("openai items");
        assert_eq!(openai_items.len(), 1);
        assert_eq!(openai_items[0].value, "*******xyz");
        assert_eq!(openai_items[0].label, "Primary");
        assert!(openai_items[0].active);

        let libre_items = masked_state
            .states
            .get(SecretKeys::LIBRE_URL)
            .and_then(Option::as_ref)
            .expect("libre_url items");
        assert_eq!(libre_items[0].value, "https://libre.internal.local:5000");

        let exposed = SecretService::new(repo, true);
        let exposed_state = exposed
            .read_secret_state()
            .await
            .expect("read secret state with exposure enabled");
        assert!(!exposed_state.states.contains_key(SecretKeys::MIGRATED));
        let exposed_openai = exposed_state
            .states
            .get(SecretKeys::OPENAI)
            .and_then(Option::as_ref)
            .expect("exposed openai items");
        assert_eq!(exposed_openai[0].value, "sk-1234567890xyz");
        let exposed_libre = exposed_state
            .states
            .get(SecretKeys::LIBRE_URL)
            .and_then(Option::as_ref)
            .expect("exposed libre items");
        assert_eq!(exposed_libre[0].value, "https://libre.internal.local:5000");
    }

    #[test]
    fn mask_secret_value_handles_length_boundaries_and_multibyte_utf8() {
        assert_eq!(SecretService::mask_secret_value("", false), "**********");
        assert_eq!(SecretService::mask_secret_value("a", false), "**********");
        assert_eq!(SecretService::mask_secret_value("🚀", false), "**********");
        assert_eq!(
            SecretService::mask_secret_value("0123456789", false),
            "**********"
        );
        // 10 CJK characters = 30 UTF-8 bytes, still <= 10 scalar values -> must not leak suffix.
        assert_eq!(
            SecretService::mask_secret_value("一二三四五六七八九十", false),
            "**********"
        );

        assert_eq!(
            SecretService::mask_secret_value("0123456789A", false),
            "*******89A"
        );
        assert_eq!(
            SecretService::mask_secret_value("abcdefgh🚀中文", false),
            "*******🚀中文"
        );

        assert_eq!(SecretService::mask_secret_value("short", true), "short");
        assert_eq!(
            SecretService::mask_secret_value("abcdefgh🚀中文", true),
            "abcdefgh🚀中文"
        );
    }

    #[tokio::test]
    async fn find_secret_returns_not_found_for_missing_or_empty_value() {
        let mut seeded = Secrets::new();
        seeded.write_secret(
            SecretKeys::LIBRE_URL.to_string(),
            String::new(),
            "empty".to_string(),
        );
        seeded.write_secret(
            SecretKeys::OPENAI.to_string(),
            String::new(),
            "empty-openai".to_string(),
        );

        let repo = Arc::new(InMemorySecretRepository::new(seeded));
        let restricted = SecretService::new(repo.clone(), false);
        assert!(matches!(
            restricted.find_secret(SecretKeys::LINGVA_URL, None).await,
            Err(ApplicationError::NotFound(_))
        ));
        assert!(matches!(
            restricted.find_secret(SecretKeys::LIBRE_URL, None).await,
            Err(ApplicationError::NotFound(_))
        ));

        let exposed = SecretService::new(repo, true);
        assert!(matches!(
            exposed.find_secret(SecretKeys::CLAUDE, None).await,
            Err(ApplicationError::NotFound(_))
        ));
        assert!(matches!(
            exposed.find_secret(SecretKeys::OPENAI, None).await,
            Err(ApplicationError::NotFound(_))
        ));
    }
}
