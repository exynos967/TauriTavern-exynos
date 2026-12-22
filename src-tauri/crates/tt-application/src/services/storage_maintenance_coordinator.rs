use std::sync::Arc;

use tokio::sync::RwLock;
use tt_domain::errors::DomainError;
use tt_ports::database::{DatabaseFileAccess, DatabaseMaintenanceGuard, PrimaryStorageMaintenance};

pub struct StorageMaintenanceCoordinator {
    primary_storages: Vec<Arc<dyn PrimaryStorageMaintenance>>,
    maintenance: Arc<RwLock<()>>,
}

impl StorageMaintenanceCoordinator {
    pub fn new(primary_storages: Vec<Arc<dyn PrimaryStorageMaintenance>>) -> Self {
        Self {
            primary_storages,
            maintenance: Arc::new(RwLock::new(())),
        }
    }

    pub fn with_primary_storage(primary_storage: Arc<dyn PrimaryStorageMaintenance>) -> Self {
        Self::new(vec![primary_storage])
    }

    pub fn with_maintenance_hook(mut self, hook: Arc<dyn PrimaryStorageMaintenance>) -> Self {
        self.primary_storages.push(hook);
        self
    }

    /// Keep the guard through archive IO: flushing alone does not freeze live files.
    pub async fn prepare_archive(
        &self,
        importing: bool,
    ) -> Result<DatabaseMaintenanceGuard, DomainError> {
        let mut guards = Vec::with_capacity(1 + self.primary_storages.len());
        guards.push(self.maintenance.clone().write_owned().await);
        for primary in &self.primary_storages {
            guards.push(primary.prepare_maintenance(importing, false).await?);
        }
        Ok(DatabaseMaintenanceGuard::new(guards))
    }
}

#[async_trait::async_trait]
impl DatabaseFileAccess for StorageMaintenanceCoordinator {
    async fn prepare_sync(&self, receiving: bool) -> Result<DatabaseMaintenanceGuard, DomainError> {
        // Concurrent transfers in opposite directions must not wait on each other's lock.
        let mut guards = Vec::with_capacity(1 + self.primary_storages.len());
        let guard = self.maintenance.clone().try_write_owned().map_err(|_| {
            DomainError::InvalidData(
                "Storage is busy; retry synchronization when the current operation finishes".into(),
            )
        })?;
        guards.push(guard);
        for primary in &self.primary_storages {
            guards.push(primary.prepare_sync_maintenance(receiving).await?);
        }
        Ok(DatabaseMaintenanceGuard::new(guards))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{Future, poll_fn};
    use std::sync::Mutex;
    use std::task::Poll;
    use tokio::sync::OwnedRwLockWriteGuard;

    struct RecordingHook {
        name: &'static str,
        lock: Arc<RwLock<()>>,
        events: Arc<Mutex<Vec<String>>>,
        fail_on_prepare: bool,
    }

    impl RecordingHook {
        fn new(name: &'static str, events: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                name,
                lock: Arc::new(RwLock::new(())),
                events,
                fail_on_prepare: false,
            }
        }

        fn failing(name: &'static str, events: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                name,
                lock: Arc::new(RwLock::new(())),
                events,
                fail_on_prepare: true,
            }
        }
    }

    #[async_trait::async_trait]
    impl PrimaryStorageMaintenance for RecordingHook {
        async fn prepare_maintenance(
            &self,
            close_connections: bool,
            non_blocking: bool,
        ) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
            self.events.lock().unwrap().push(format!(
                "{}:archive(close={close_connections},non_blocking={non_blocking})",
                self.name
            ));
            if self.fail_on_prepare {
                return Err(DomainError::InternalError(format!("{} failed", self.name)));
            }
            Ok(self.lock.clone().write_owned().await)
        }

        async fn prepare_sync_maintenance(
            &self,
            receiving: bool,
        ) -> Result<OwnedRwLockWriteGuard<()>, DomainError> {
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:sync(receiving={receiving})", self.name));
            if self.fail_on_prepare {
                return Err(DomainError::InternalError(format!("{} failed", self.name)));
            }
            self.lock
                .clone()
                .try_write_owned()
                .map_err(|_| DomainError::InvalidData(format!("{} busy", self.name)))
        }
    }

    #[tokio::test]
    async fn archive_coordination_is_exclusive_and_conflicting_sync_fails_without_waiting() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sqlite_hook = Arc::new(RecordingHook::new("sqlite", Arc::clone(&events)));
        let vector_hook = Arc::new(RecordingHook::new("vector", Arc::clone(&events)));
        let coordinator = StorageMaintenanceCoordinator::with_primary_storage(sqlite_hook.clone())
            .with_maintenance_hook(vector_hook.clone());

        let first_archive = coordinator.prepare_archive(true).await.unwrap();
        // Both hook locks are held exclusively while the guard is alive.
        assert!(sqlite_hook.lock.try_read().is_err());
        assert!(vector_hook.lock.try_read().is_err());

        // A second archive waits rather than failing.
        let mut second_archive = Box::pin(coordinator.prepare_archive(false));
        assert!(
            poll_fn(|cx| Poll::Ready(second_archive.as_mut().poll(cx)))
                .await
                .is_pending()
        );

        // Conflicting sync fails immediately without waiting.
        let mut conflicting_sync = Box::pin(coordinator.prepare_sync(true));
        let sync_result = poll_fn(|cx| Poll::Ready(conflicting_sync.as_mut().poll(cx))).await;
        assert!(matches!(
            sync_result,
            Poll::Ready(Err(DomainError::InvalidData(_)))
        ));

        // Dropping the first guard releases both the coordinator lock and hook locks,
        // allowing the queued archive to proceed.
        drop(first_archive);
        let second_guard = second_archive.await.unwrap();
        assert!(sqlite_hook.lock.try_read().is_err());
        assert!(vector_hook.lock.try_read().is_err());
        drop(second_guard);

        assert!(sqlite_hook.lock.try_read().is_ok());
        assert!(vector_hook.lock.try_read().is_ok());
    }

    #[tokio::test]
    async fn sync_coordination_fails_fast_on_conflict_and_releases_locks_on_drop() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sqlite_hook = Arc::new(RecordingHook::new("sqlite", Arc::clone(&events)));
        let vector_hook = Arc::new(RecordingHook::new("vector", Arc::clone(&events)));
        let coordinator =
            StorageMaintenanceCoordinator::new(vec![sqlite_hook.clone(), vector_hook.clone()]);

        let sync_guard = coordinator.prepare_sync(false).await.unwrap();
        assert!(sqlite_hook.lock.try_read().is_err());
        assert!(vector_hook.lock.try_read().is_err());

        let mut conflicting_sync = Box::pin(coordinator.prepare_sync(true));
        assert!(matches!(
            poll_fn(|cx| Poll::Ready(conflicting_sync.as_mut().poll(cx))).await,
            Poll::Ready(Err(DomainError::InvalidData(_)))
        ));

        let mut waiting_archive = Box::pin(coordinator.prepare_archive(false));
        assert!(
            poll_fn(|cx| Poll::Ready(waiting_archive.as_mut().poll(cx)))
                .await
                .is_pending()
        );

        drop(sync_guard);
        let archive_guard = waiting_archive.await.unwrap();
        drop(archive_guard);

        assert!(sqlite_hook.lock.try_read().is_ok());
        assert!(vector_hook.lock.try_read().is_ok());
    }

    #[tokio::test]
    async fn hooks_execute_in_registration_order_and_unwind_on_failure() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let first = Arc::new(RecordingHook::new("first", Arc::clone(&events)));
        let second = Arc::new(RecordingHook::new("second", Arc::clone(&events)));
        let coordinator = StorageMaintenanceCoordinator::with_primary_storage(first.clone())
            .with_maintenance_hook(second.clone());

        let archive_guard = coordinator.prepare_archive(true).await.unwrap();
        drop(archive_guard);
        let sync_guard = coordinator.prepare_sync(true).await.unwrap();
        drop(sync_guard);

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "first:archive(close=true,non_blocking=false)",
                "second:archive(close=true,non_blocking=false)",
                "first:sync(receiving=true)",
                "second:sync(receiving=true)",
            ]
        );

        // If a later hook fails, earlier acquired guards must be released cleanly.
        let fail_events = Arc::new(Mutex::new(Vec::new()));
        let ok_hook = Arc::new(RecordingHook::new("ok", Arc::clone(&fail_events)));
        let bad_hook = Arc::new(RecordingHook::failing("bad", Arc::clone(&fail_events)));
        let failing_coordinator =
            StorageMaintenanceCoordinator::with_primary_storage(ok_hook.clone())
                .with_maintenance_hook(bad_hook);

        assert!(failing_coordinator.prepare_archive(false).await.is_err());
        assert!(ok_hook.lock.try_read().is_ok());

        assert!(failing_coordinator.prepare_sync(false).await.is_err());
        assert!(ok_hook.lock.try_read().is_ok());
    }
}
