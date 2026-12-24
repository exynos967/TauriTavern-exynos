use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use tt_domain::models::extension::{
    Extension, ExtensionBranch, ExtensionInstallResult, ExtensionUpdateResult, ExtensionVersion,
    GitRemote,
};
use tt_ports::repositories::extension_repository::ExtensionRepository;

use crate::errors::ApplicationError;
use crate::services::external_import_service::DownloadSources;

/// Application boundary for extension operations.
pub struct ExtensionService {
    extension_repository: Arc<dyn ExtensionRepository>,
    local_mutation_gate: Arc<Semaphore>,
}

impl ExtensionService {
    pub fn new(
        extension_repository: Arc<dyn ExtensionRepository>,
        local_mutation_gate: Arc<Semaphore>,
    ) -> Self {
        Self {
            extension_repository,
            local_mutation_gate,
        }
    }

    pub async fn get_extensions(&self) -> Result<Vec<Extension>, ApplicationError> {
        tracing::debug!("Getting all extensions");
        self.extension_repository
            .discover_extensions()
            .await
            .map_err(Into::into)
    }

    pub async fn install_extension(
        &self,
        url: &str,
        global: bool,
        branch: Option<String>,
        sources: &dyn DownloadSources,
    ) -> Result<ExtensionInstallResult, ApplicationError> {
        tracing::debug!("Installing extension");
        let remote = GitRemote::parse(url)?;
        // Keep the shared mutation permit free while waiting for consent.
        sources.allow(remote.url()).await?;
        let _permit = self.try_mutation_permit()?;
        self.extension_repository
            .install_extension(&remote, global, branch)
            .await
            .map_err(Into::into)
    }

    pub async fn update_extension(
        &self,
        extension_name: &str,
        global: bool,
    ) -> Result<ExtensionUpdateResult, ApplicationError> {
        tracing::debug!("Updating extension: {}", extension_name);
        let _permit = self.try_mutation_permit()?;
        self.extension_repository
            .update_extension(extension_name, global)
            .await
            .map_err(Into::into)
    }

    pub async fn delete_extension(
        &self,
        extension_name: &str,
        global: bool,
    ) -> Result<(), ApplicationError> {
        tracing::debug!("Deleting extension: {}", extension_name);
        let _permit = self.try_mutation_permit()?;
        self.extension_repository
            .delete_extension(extension_name, global)
            .await
            .map_err(Into::into)
    }

    pub async fn get_extension_version(
        &self,
        extension_name: &str,
        global: bool,
    ) -> Result<ExtensionVersion, ApplicationError> {
        tracing::debug!("Getting extension version: {}", extension_name);
        self.extension_repository
            .get_extension_version(extension_name, global)
            .await
            .map_err(Into::into)
    }

    pub async fn get_extension_branches(
        &self,
        extension_name: &str,
        global: bool,
    ) -> Result<Vec<ExtensionBranch>, ApplicationError> {
        tracing::debug!("Getting extension branches: {}", extension_name);
        self.extension_repository
            .get_extension_branches(extension_name, global)
            .await
            .map_err(Into::into)
    }

    pub async fn switch_extension_branch(
        &self,
        extension_name: &str,
        branch: &str,
        global: bool,
    ) -> Result<(), ApplicationError> {
        tracing::debug!(
            "Switching extension {} to branch {}",
            extension_name,
            branch
        );
        let _permit = self.try_mutation_permit()?;
        self.extension_repository
            .switch_extension_branch(extension_name, branch, global)
            .await
            .map_err(Into::into)
    }

    pub async fn move_extension(
        &self,
        extension_name: &str,
        source: &str,
        destination: &str,
    ) -> Result<(), ApplicationError> {
        tracing::debug!(
            "Moving extension: {} from {} to {}",
            extension_name,
            source,
            destination
        );
        let _permit = self.try_mutation_permit()?;
        self.extension_repository
            .move_extension(extension_name, source, destination)
            .await
            .map_err(Into::into)
    }

    fn try_mutation_permit(&self) -> Result<OwnedSemaphorePermit, ApplicationError> {
        self.local_mutation_gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                ApplicationError::Conflict("Another local mutation is already running".to_string())
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use tt_domain::errors::DomainError;
    use url::Url;

    use super::*;

    struct ReadOnlyRepository;

    #[async_trait]
    impl ExtensionRepository for ReadOnlyRepository {
        async fn discover_extensions(&self) -> Result<Vec<Extension>, DomainError> {
            Ok(Vec::new())
        }

        async fn install_extension(
            &self,
            _remote: &GitRemote,
            _global: bool,
            _branch: Option<String>,
        ) -> Result<ExtensionInstallResult, DomainError> {
            unreachable!()
        }

        async fn update_extension(
            &self,
            _extension_name: &str,
            _global: bool,
        ) -> Result<ExtensionUpdateResult, DomainError> {
            unreachable!()
        }

        async fn delete_extension(
            &self,
            _extension_name: &str,
            _global: bool,
        ) -> Result<(), DomainError> {
            unreachable!()
        }

        async fn get_extension_version(
            &self,
            _extension_name: &str,
            _global: bool,
        ) -> Result<ExtensionVersion, DomainError> {
            Ok(ExtensionVersion {
                current_branch_name: String::new(),
                current_commit_hash: String::new(),
                is_up_to_date: true,
                remote_url: String::new(),
            })
        }

        async fn get_extension_branches(
            &self,
            _extension_name: &str,
            _global: bool,
        ) -> Result<Vec<ExtensionBranch>, DomainError> {
            Ok(Vec::new())
        }

        async fn switch_extension_branch(
            &self,
            _extension_name: &str,
            _branch: &str,
            _global: bool,
        ) -> Result<(), DomainError> {
            Ok(())
        }

        async fn move_extension(
            &self,
            _extension_name: &str,
            _source: &str,
            _destination: &str,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    struct RefusingSources {
        gate: Arc<Semaphore>,
        asked: Mutex<Vec<(String, usize)>>,
    }

    #[async_trait]
    impl DownloadSources for RefusingSources {
        async fn allow(&self, url: &Url) -> Result<(), DomainError> {
            self.asked
                .lock()
                .expect("asked lock")
                .push((url.to_string(), self.gate.available_permits()));
            Err(DomainError::Cancelled("refused".to_string()))
        }
    }

    #[tokio::test]
    async fn install_asks_for_the_remote_while_the_gate_is_free() {
        let gate = Arc::new(Semaphore::new(1));
        let service = ExtensionService::new(Arc::new(ReadOnlyRepository), gate.clone());
        let sources = RefusingSources {
            gate,
            asked: Mutex::default(),
        };
        let remote = "https://git.example.test/owner/repo.git";

        let error = service
            .install_extension(remote, false, None, &sources)
            .await
            .expect_err("a refused source installs nothing");

        assert!(matches!(error, ApplicationError::Cancelled(_)));
        assert_eq!(
            *sources.asked.lock().expect("asked lock"),
            [(remote.to_string(), 1)]
        );
    }

    #[tokio::test]
    async fn shared_gate_is_fail_fast_for_mutations_but_not_reads() {
        let gate = Arc::new(Semaphore::new(1));
        let held = gate.clone().try_acquire_owned().unwrap();
        let service = ExtensionService::new(Arc::new(ReadOnlyRepository), gate);

        assert!(matches!(
            service.try_mutation_permit(),
            Err(ApplicationError::Conflict(_))
        ));
        assert!(service.get_extensions().await.is_ok());
        assert!(
            service
                .get_extension_version("extension", false)
                .await
                .is_ok()
        );
        assert!(
            service
                .get_extension_branches("extension", false)
                .await
                .is_ok()
        );
        assert!(matches!(
            service
                .switch_extension_branch("extension", "main", false)
                .await,
            Err(ApplicationError::Conflict(_))
        ));

        drop(held);
        assert!(service.try_mutation_permit().is_ok());
    }

    struct AllowingSources;

    #[async_trait]
    impl DownloadSources for AllowingSources {
        async fn allow(&self, _url: &Url) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct BlockingMutationRepository {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        active: std::sync::atomic::AtomicUsize,
        calls: Mutex<Vec<&'static str>>,
    }

    impl BlockingMutationRepository {
        fn new() -> (Self, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            (
                Self {
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                    active: std::sync::atomic::AtomicUsize::new(0),
                    calls: Mutex::default(),
                },
                entered,
                release,
            )
        }

        async fn hold_exclusively(&self, op: &'static str) {
            use std::sync::atomic::Ordering;
            self.calls.lock().unwrap().push(op);
            if self.active.fetch_add(1, Ordering::SeqCst) > 0 {
                self.active.fetch_sub(1, Ordering::SeqCst);
                panic!("concurrent mutation `{op}` entered repository while gate was held");
            }
            self.entered.notify_one();
            self.release.notified().await;
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl ExtensionRepository for BlockingMutationRepository {
        async fn discover_extensions(&self) -> Result<Vec<Extension>, DomainError> {
            Ok(Vec::new())
        }

        async fn install_extension(
            &self,
            _remote: &GitRemote,
            _global: bool,
            _branch: Option<String>,
        ) -> Result<ExtensionInstallResult, DomainError> {
            self.calls.lock().unwrap().push("install");
            unreachable!("blocked install must fail before reaching repository")
        }

        async fn update_extension(
            &self,
            _extension_name: &str,
            _global: bool,
        ) -> Result<ExtensionUpdateResult, DomainError> {
            self.hold_exclusively("update").await;
            Ok(ExtensionUpdateResult {
                short_commit_hash: "abc1234".to_string(),
                extension_path: "/tmp/ext".to_string(),
                is_up_to_date: true,
                remote_url: "https://git.example.test/owner/repo.git".to_string(),
            })
        }

        async fn delete_extension(
            &self,
            _extension_name: &str,
            _global: bool,
        ) -> Result<(), DomainError> {
            self.hold_exclusively("delete").await;
            Ok(())
        }

        async fn get_extension_version(
            &self,
            _extension_name: &str,
            _global: bool,
        ) -> Result<ExtensionVersion, DomainError> {
            unreachable!()
        }

        async fn get_extension_branches(
            &self,
            _extension_name: &str,
            _global: bool,
        ) -> Result<Vec<ExtensionBranch>, DomainError> {
            unreachable!()
        }

        async fn switch_extension_branch(
            &self,
            _extension_name: &str,
            _branch: &str,
            _global: bool,
        ) -> Result<(), DomainError> {
            unreachable!()
        }

        async fn move_extension(
            &self,
            _extension_name: &str,
            _source: &str,
            _destination: &str,
        ) -> Result<(), DomainError> {
            self.hold_exclusively("move").await;
            Ok(())
        }
    }

    #[tokio::test]
    async fn shared_mutation_gate_enforces_exclusivity_across_update_delete_and_move() {
        let (repo, entered, release) = BlockingMutationRepository::new();
        let repo = Arc::new(repo);
        let gate = Arc::new(Semaphore::new(1));
        let service = Arc::new(ExtensionService::new(repo.clone(), gate));

        // 1. Hold gate inside update_extension -> delete, move, update, install must fail fast.
        let entered_wait = entered.notified();
        tokio::pin!(entered_wait);
        let svc = Arc::clone(&service);
        let update_task = tokio::spawn(async move { svc.update_extension("ext", false).await });
        entered_wait.await;

        assert!(matches!(
            service.delete_extension("ext", false).await,
            Err(ApplicationError::Conflict(_))
        ));
        assert!(matches!(
            service.move_extension("ext", "local", "global").await,
            Err(ApplicationError::Conflict(_))
        ));
        assert!(matches!(
            service.update_extension("ext", false).await,
            Err(ApplicationError::Conflict(_))
        ));
        assert!(matches!(
            service
                .install_extension(
                    "https://git.example.test/owner/repo.git",
                    false,
                    None,
                    &AllowingSources,
                )
                .await,
            Err(ApplicationError::Conflict(_))
        ));
        release.notify_one();
        update_task.await.unwrap().expect("update completes");

        // 2. Hold gate inside delete_extension -> update and move must fail fast.
        let entered_wait = entered.notified();
        tokio::pin!(entered_wait);
        let svc = Arc::clone(&service);
        let delete_task = tokio::spawn(async move { svc.delete_extension("ext", false).await });
        entered_wait.await;

        assert!(matches!(
            service.update_extension("ext", false).await,
            Err(ApplicationError::Conflict(_))
        ));
        assert!(matches!(
            service.move_extension("ext", "local", "global").await,
            Err(ApplicationError::Conflict(_))
        ));
        release.notify_one();
        delete_task.await.unwrap().expect("delete completes");

        // 3. Hold gate inside move_extension -> update and delete must fail fast.
        let entered_wait = entered.notified();
        tokio::pin!(entered_wait);
        let svc = Arc::clone(&service);
        let move_task =
            tokio::spawn(async move { svc.move_extension("ext", "local", "global").await });
        entered_wait.await;

        assert!(matches!(
            service.update_extension("ext", false).await,
            Err(ApplicationError::Conflict(_))
        ));
        assert!(matches!(
            service.delete_extension("ext", false).await,
            Err(ApplicationError::Conflict(_))
        ));
        release.notify_one();
        move_task.await.unwrap().expect("move completes");

        assert_eq!(
            *repo.calls.lock().unwrap(),
            vec!["update", "delete", "move"]
        );
    }

    #[tokio::test]
    async fn install_extension_validates_url_before_asking_source_grant() {
        let gate = Arc::new(Semaphore::new(1));
        let service = ExtensionService::new(Arc::new(ReadOnlyRepository), gate.clone());
        let sources = RefusingSources {
            gate,
            asked: Mutex::default(),
        };

        for invalid_url in [
            "not-a-url",
            "ssh://git.example.test/owner/repo.git",
            "https://user:pass@git.example.test/owner/repo.git",
            "https://git.example.test/owner/repo.git?ref=main",
            "https://git.example.test/owner/repo.git#frag",
            "https://git.example.test/",
        ] {
            let err = service
                .install_extension(invalid_url, false, None, &sources)
                .await
                .expect_err(&format!("invalid URL {invalid_url:?} must fail"));
            assert!(
                matches!(err, ApplicationError::ValidationError(_)),
                "expected ValidationError for {invalid_url:?}, got {err:?}"
            );
        }

        assert!(
            sources.asked.lock().expect("asked lock").is_empty(),
            "source grant must never be requested for invalid Git remote URLs"
        );
    }
}
