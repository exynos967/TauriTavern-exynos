use std::collections::HashMap;
use std::path::PathBuf;

use tokio::sync::Mutex;

use ttsync_contract::peer::DeviceId;

use crate::tt_sync::store::TtSyncStore;
use tt_domain::errors::DomainError;
use tt_domain::models::tt_sync::{TtSyncIdentity, TtSyncPairedServer};
use tt_ports::sync::TtSyncRepository;

pub struct TtSyncRuntime {
    pub sync_root: PathBuf,
    pub store: TtSyncStore,
    paired_servers_cache: Mutex<Option<HashMap<String, TtSyncPairedServer>>>,
}

#[async_trait::async_trait]
impl TtSyncRepository for TtSyncRuntime {
    async fn load_or_create_identity(&self) -> Result<TtSyncIdentity, DomainError> {
        self.store.load_or_create_identity().await
    }

    async fn load_paired_servers(&self) -> Result<Vec<TtSyncPairedServer>, DomainError> {
        TtSyncRuntime::load_paired_servers(self).await
    }

    async fn upsert_paired_server(&self, server: TtSyncPairedServer) -> Result<(), DomainError> {
        TtSyncRuntime::upsert_paired_server(self, server).await
    }

    async fn remove_paired_server(&self, server_device_id: &DeviceId) -> Result<(), DomainError> {
        TtSyncRuntime::remove_paired_server(self, server_device_id).await
    }
}

impl TtSyncRuntime {
    pub fn new(sync_root: PathBuf, store_root: PathBuf) -> Self {
        Self {
            sync_root,
            store: TtSyncStore::new(store_root),
            paired_servers_cache: Mutex::new(None),
        }
    }

    pub async fn load_paired_servers(&self) -> Result<Vec<TtSyncPairedServer>, DomainError> {
        let cached = {
            let cache = self.paired_servers_cache.lock().await;
            cache
                .as_ref()
                .map(|servers| servers.values().cloned().collect::<Vec<_>>())
        };
        if let Some(servers) = cached {
            return Ok(servers);
        }

        let servers = self.store.load_paired_servers().await?;
        let map = servers
            .iter()
            .cloned()
            .map(|server| (server.server_device_id.to_string(), server))
            .collect::<HashMap<_, _>>();
        {
            let mut cache = self.paired_servers_cache.lock().await;
            if cache.is_none() {
                *cache = Some(map);
            }
        }

        Ok(servers)
    }

    pub async fn get_paired_server(
        &self,
        server_device_id: &DeviceId,
    ) -> Result<TtSyncPairedServer, DomainError> {
        let cached = {
            let cache = self.paired_servers_cache.lock().await;
            cache
                .as_ref()
                .and_then(|map| map.get(server_device_id.as_str()).cloned())
        };
        if let Some(server) = cached {
            return Ok(server);
        }

        let servers = self.store.load_paired_servers().await?;
        let map = servers
            .into_iter()
            .map(|server| (server.server_device_id.to_string(), server))
            .collect::<HashMap<_, _>>();

        let result = map.get(server_device_id.as_str()).cloned().ok_or_else(|| {
            DomainError::NotFound(format!(
                "Paired TT-Sync server not found: {}",
                server_device_id
            ))
        })?;

        {
            let mut cache = self.paired_servers_cache.lock().await;
            if cache.is_none() {
                *cache = Some(map);
            }
        }

        Ok(result)
    }

    pub async fn upsert_paired_server(
        &self,
        server: TtSyncPairedServer,
    ) -> Result<(), DomainError> {
        self.store.upsert_paired_server(server.clone()).await?;

        let mut cache = self.paired_servers_cache.lock().await;
        if let Some(map) = cache.as_mut() {
            map.insert(server.server_device_id.to_string(), server);
        }

        Ok(())
    }

    pub async fn remove_paired_server(
        &self,
        server_device_id: &DeviceId,
    ) -> Result<(), DomainError> {
        self.store.remove_paired_server(server_device_id).await?;

        let mut cache = self.paired_servers_cache.lock().await;
        if let Some(map) = cache.as_mut() {
            map.remove(server_device_id.as_str());
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use ttsync_contract::peer::Permissions;

    fn sample_server(
        id: &str,
        name: &str,
        base_url: &str,
        last_sync_ms: Option<u64>,
    ) -> TtSyncPairedServer {
        TtSyncPairedServer {
            server_device_id: DeviceId::new(id.to_string()).expect("valid device id"),
            server_device_name: name.to_string(),
            base_url: base_url.to_string(),
            spki_sha256: "a".repeat(43),
            permissions: Permissions {
                read: true,
                write: true,
                mirror_delete: false,
            },
            paired_at_ms: 1_000,
            last_sync_ms,
        }
    }

    #[tokio::test]
    async fn warmed_cache_updates_in_place_on_upsert_and_evicts_disk_and_cache_on_remove() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let sync_root = temp.path().join("sync");
        let store_root = temp.path().join("store");
        let runtime = TtSyncRuntime::new(sync_root, store_root.clone());
        let external_store = TtSyncStore::new(store_root.clone());

        let id_a = DeviceId::new("550e8400-e29b-41d4-a716-446655440101".to_string()).unwrap();
        let id_b = DeviceId::new("550e8400-e29b-41d4-a716-446655440102".to_string()).unwrap();
        let id_disk_only =
            DeviceId::new("550e8400-e29b-41d4-a716-446655440103".to_string()).unwrap();
        let server_a_v1 = sample_server(id_a.as_str(), "Home NAS", "https://nas.local:8443", None);

        // Seed disk before warming cache so `load_paired_servers` populates the in-memory map.
        runtime
            .store
            .upsert_paired_server(server_a_v1.clone())
            .await
            .expect("seed initial server");
        let warmed = runtime.load_paired_servers().await.expect("warm cache");
        assert_eq!(warmed.len(), 1);
        assert_eq!(warmed[0].server_device_name, "Home NAS");

        // Mutate disk behind `runtime`'s back so on-disk state diverges from the warmed cache.
        external_store
            .upsert_paired_server(sample_server(
                id_a.as_str(),
                "Disk Drift NAS",
                "https://drift.local:8443",
                Some(999),
            ))
            .await
            .expect("mutate server_a directly on disk");
        external_store
            .upsert_paired_server(sample_server(
                id_disk_only.as_str(),
                "Disk Only Server",
                "https://disk-only.local:8443",
                None,
            ))
            .await
            .expect("insert disk-only server");

        // Warmed in-memory reads must continue serving the cached snapshot, not diverged disk.
        let cached_list = runtime
            .load_paired_servers()
            .await
            .expect("load from warmed cache after disk drift");
        assert_eq!(cached_list.len(), 1);
        assert_eq!(cached_list[0].server_device_id, id_a);
        assert_eq!(cached_list[0].server_device_name, "Home NAS");
        assert_eq!(cached_list[0].base_url, "https://nas.local:8443");
        assert_eq!(cached_list[0].last_sync_ms, None);

        let cached_a = runtime
            .get_paired_server(&id_a)
            .await
            .expect("get server_a from warmed cache after disk drift");
        assert_eq!(cached_a.server_device_name, "Home NAS");
        assert_eq!(cached_a.base_url, "https://nas.local:8443");
        assert_eq!(cached_a.last_sync_ms, None);

        // Upsert an update to existing `server_a` and a new `server_b` while cache is warm.
        let server_a_v2 = sample_server(
            id_a.as_str(),
            "Home NAS Updated",
            "https://nas-v2.local:8443",
            Some(42_000),
        );
        let server_b = sample_server(
            id_b.as_str(),
            "Cloud Relay",
            "https://relay.example:8443",
            None,
        );
        runtime
            .upsert_paired_server(server_a_v2.clone())
            .await
            .expect("upsert updated server_a");
        runtime
            .upsert_paired_server(server_b.clone())
            .await
            .expect("upsert new server_b");

        // Disk state must reflect both upserts (alongside the untouched disk-only entry).
        let disk_after_upsert = external_store
            .load_paired_servers()
            .await
            .expect("read disk after upsert");
        assert_eq!(disk_after_upsert.len(), 3);
        let disk_a = disk_after_upsert
            .iter()
            .find(|server| server.server_device_id == id_a)
            .expect("server_a persisted on disk");
        assert_eq!(disk_a.server_device_name, "Home NAS Updated");
        assert_eq!(disk_a.base_url, "https://nas-v2.local:8443");
        assert_eq!(disk_a.last_sync_ms, Some(42_000));
        let disk_b = disk_after_upsert
            .iter()
            .find(|server| server.server_device_id == id_b)
            .expect("server_b persisted on disk");
        assert_eq!(disk_b.server_device_name, "Cloud Relay");

        // Diverge `server_b` on disk too so `get_paired_server(&id_b)` proves upsert updated cache.
        external_store
            .upsert_paired_server(sample_server(
                id_b.as_str(),
                "Disk Drift Relay",
                "https://drift-relay.example:8443",
                Some(123),
            ))
            .await
            .expect("mutate server_b on disk");

        // Warmed in-memory reads must reflect both in-place updates without reloading disk.
        let fetched_a = runtime
            .get_paired_server(&id_a)
            .await
            .expect("get updated server_a from warm cache");
        assert_eq!(fetched_a.server_device_name, "Home NAS Updated");
        assert_eq!(fetched_a.base_url, "https://nas-v2.local:8443");
        assert_eq!(fetched_a.last_sync_ms, Some(42_000));

        let fetched_b = runtime
            .get_paired_server(&id_b)
            .await
            .expect("get inserted server_b from warm cache");
        assert_eq!(fetched_b.server_device_name, "Cloud Relay");

        let mut loaded = runtime
            .load_paired_servers()
            .await
            .expect("load updated warm cache");
        loaded.sort_by(|left, right| {
            left.server_device_id
                .as_str()
                .cmp(right.server_device_id.as_str())
        });
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].server_device_name, "Home NAS Updated");
        assert_eq!(loaded[1].server_device_name, "Cloud Relay");

        // Removing `id_a` must evict it from BOTH the warmed in-memory cache and disk.
        runtime
            .remove_paired_server(&id_a)
            .await
            .expect("remove server_a");

        let remaining_cached = runtime
            .load_paired_servers()
            .await
            .expect("load after remove");
        assert_eq!(remaining_cached.len(), 1);
        assert_eq!(remaining_cached[0].server_device_id, id_b);
        assert_eq!(remaining_cached[0].server_device_name, "Cloud Relay");
        assert!(matches!(
            runtime.get_paired_server(&id_a).await,
            Err(DomainError::NotFound(_))
        ));

        let remaining_disk = external_store
            .load_paired_servers()
            .await
            .expect("read disk after remove");
        assert!(!remaining_disk.iter().any(|s| s.server_device_id == id_a));
        assert!(remaining_disk.iter().any(|s| s.server_device_id == id_b));
        assert!(
            remaining_disk
                .iter()
                .any(|s| s.server_device_id == id_disk_only)
        );
    }

    #[tokio::test]
    async fn get_paired_server_warms_cold_cache_and_evicts_cleanly_on_remove() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store_root = temp.path().join("store");
        let runtime = TtSyncRuntime::new(temp.path().join("sync"), store_root.clone());
        let external_store = TtSyncStore::new(store_root.clone());

        let id = DeviceId::new("550e8400-e29b-41d4-a716-446655440201".to_string()).unwrap();
        let unknown = DeviceId::new("550e8400-e29b-41d4-a716-446655440202".to_string()).unwrap();
        let disk_only_id =
            DeviceId::new("550e8400-e29b-41d4-a716-446655440203".to_string()).unwrap();
        runtime
            .store
            .upsert_paired_server(sample_server(
                id.as_str(),
                "Office Server",
                "https://office.local:8443",
                None,
            ))
            .await
            .expect("seed server");

        let loaded = runtime
            .get_paired_server(&id)
            .await
            .expect("cold get warms cache");
        assert_eq!(loaded.server_device_name, "Office Server");

        // Remove `id` directly from disk and add a disk-only server to prove cache stays warm.
        external_store
            .remove_paired_server(&id)
            .await
            .expect("remove server directly from disk");
        external_store
            .upsert_paired_server(sample_server(
                disk_only_id.as_str(),
                "Disk Only Office",
                "https://disk-office.local:8443",
                None,
            ))
            .await
            .expect("insert disk-only server");

        // Both `get_paired_server` and `load_paired_servers` must still serve the warmed cache.
        let still_cached = runtime
            .get_paired_server(&id)
            .await
            .expect("warm cache serves removed-on-disk entry");
        assert_eq!(still_cached.server_device_name, "Office Server");
        let cached_all = runtime
            .load_paired_servers()
            .await
            .expect("load_paired_servers uses cache warmed by get_paired_server");
        assert_eq!(cached_all.len(), 1);
        assert_eq!(cached_all[0].server_device_id, id);
        assert_eq!(cached_all[0].server_device_name, "Office Server");
        assert!(matches!(
            runtime.get_paired_server(&unknown).await,
            Err(DomainError::NotFound(_))
        ));

        // Upsert must update BOTH the warmed cache and the on-disk store.
        runtime
            .upsert_paired_server(sample_server(
                id.as_str(),
                "Office Server Updated",
                "https://office-v2.local:8443",
                Some(7_000),
            ))
            .await
            .expect("upsert updated office server");
        let updated_cached = runtime
            .get_paired_server(&id)
            .await
            .expect("get updated server from cache");
        assert_eq!(updated_cached.server_device_name, "Office Server Updated");
        assert_eq!(updated_cached.last_sync_ms, Some(7_000));
        let disk_after_upsert = external_store
            .load_paired_servers()
            .await
            .expect("read disk after upsert");
        let disk_entry = disk_after_upsert
            .iter()
            .find(|s| s.server_device_id == id)
            .expect("updated server persisted on disk");
        assert_eq!(disk_entry.server_device_name, "Office Server Updated");
        assert_eq!(disk_entry.last_sync_ms, Some(7_000));

        // Remove must evict from BOTH the warmed cache and disk.
        runtime
            .remove_paired_server(&id)
            .await
            .expect("remove server");
        assert!(
            runtime
                .load_paired_servers()
                .await
                .expect("cache evicted without reloading disk")
                .is_empty()
        );
        assert!(matches!(
            runtime.get_paired_server(&id).await,
            Err(DomainError::NotFound(_))
        ));
        let disk_after_remove = external_store
            .load_paired_servers()
            .await
            .expect("read disk after remove");
        assert!(!disk_after_remove.iter().any(|s| s.server_device_id == id));
        assert!(
            disk_after_remove
                .iter()
                .any(|s| s.server_device_id == disk_only_id)
        );
    }
}
