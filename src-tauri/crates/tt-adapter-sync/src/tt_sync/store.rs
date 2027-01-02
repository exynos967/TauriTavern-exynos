use std::path::PathBuf;

use ttsync_core::crypto::random_base64url;
use uuid::Uuid;

use crate::json_file::{read_json_file, write_json_file};
use tt_domain::errors::DomainError;
use tt_domain::models::tt_sync::{TtSyncIdentity, TtSyncPairedServer};

pub struct TtSyncStore {
    tt_sync_dir: PathBuf,
}

impl TtSyncStore {
    pub fn new(default_user_dir: PathBuf) -> Self {
        Self {
            tt_sync_dir: default_user_dir
                .join("user")
                .join("lan-sync")
                .join("tt-sync-v2"),
        }
    }

    fn identity_path(&self) -> PathBuf {
        self.tt_sync_dir.join("identity.json")
    }

    fn paired_servers_path(&self) -> PathBuf {
        self.tt_sync_dir.join("paired-servers.json")
    }

    pub async fn load_or_create_identity(&self) -> Result<TtSyncIdentity, DomainError> {
        let path = self.identity_path();
        if path.is_file() {
            return read_json_file(&path).await;
        }

        let identity = TtSyncIdentity {
            device_id: ttsync_contract::peer::DeviceId::new(Uuid::new_v4().to_string())
                .expect("generated uuid must be valid"),
            device_name: "LumenTavern".to_string(),
            ed25519_seed: random_base64url(32),
        };
        write_json_file(&path, &identity).await?;
        Ok(identity)
    }

    pub async fn load_paired_servers(&self) -> Result<Vec<TtSyncPairedServer>, DomainError> {
        let path = self.paired_servers_path();
        if !path.is_file() {
            return Ok(Vec::new());
        }
        read_json_file(&path).await
    }

    pub async fn save_paired_servers(
        &self,
        servers: &[TtSyncPairedServer],
    ) -> Result<(), DomainError> {
        let path = self.paired_servers_path();
        write_json_file(&path, servers).await
    }

    pub async fn upsert_paired_server(
        &self,
        server: TtSyncPairedServer,
    ) -> Result<(), DomainError> {
        let mut servers = self.load_paired_servers().await?;

        if let Some(existing) = servers
            .iter_mut()
            .find(|item| item.server_device_id == server.server_device_id)
        {
            *existing = server;
        } else {
            servers.push(server);
        }

        self.save_paired_servers(&servers).await
    }

    pub async fn remove_paired_server(
        &self,
        server_device_id: &ttsync_contract::peer::DeviceId,
    ) -> Result<(), DomainError> {
        let servers = self.load_paired_servers().await?;
        let filtered = servers
            .into_iter()
            .filter(|server| &server.server_device_id != server_device_id)
            .collect::<Vec<_>>();

        self.save_paired_servers(&filtered).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn load_or_create_identity_defaults_to_lumen_tavern_and_preserves_existing() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = TtSyncStore::new(temp.path().to_path_buf());

        let created = store
            .load_or_create_identity()
            .await
            .expect("create identity");
        assert_eq!(created.device_name, "LumenTavern");

        let custom = TtSyncIdentity {
            device_name: "My Custom Device".to_string(),
            ..created.clone()
        };
        write_json_file(&store.identity_path(), &custom)
            .await
            .expect("write custom identity");

        let reloaded = store
            .load_or_create_identity()
            .await
            .expect("reload identity");
        assert_eq!(reloaded.device_id, created.device_id);
        assert_eq!(reloaded.ed25519_seed, created.ed25519_seed);
        assert_eq!(reloaded.device_name, "My Custom Device");
    }
}
