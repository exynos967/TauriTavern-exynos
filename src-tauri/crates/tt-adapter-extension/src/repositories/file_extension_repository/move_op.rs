use tokio::fs as tokio_fs;

use tt_domain::errors::DomainError;

use super::FileExtensionRepository;
use super::source_store::ExtensionStoreScope;

pub(super) async fn move_extension(
    repository: &FileExtensionRepository,
    extension_name: &str,
    source: &str,
    destination: &str,
) -> Result<(), DomainError> {
    tracing::info!(
        "Moving extension: {} from {} to {}",
        extension_name,
        source,
        destination
    );

    if source == destination {
        return Err(DomainError::InvalidData(
            "Source and destination are the same".to_string(),
        ));
    }

    let extension_folder_name = repository.extension_folder_name_from_identifier(extension_name)?;
    let (source_dir, source_scope) = resolve_move_dir(repository, source)?;
    let (destination_dir, destination_scope) = resolve_move_dir(repository, destination)?;

    let source_path = source_dir.join(&extension_folder_name);
    let destination_path = destination_dir.join(&extension_folder_name);

    if !source_path.exists() {
        return Err(DomainError::NotFound(format!(
            "Source extension does not exist at '{}'",
            source_path.display()
        )));
    }

    if destination_path.exists() {
        return Err(DomainError::Conflict(format!(
            "Destination extension already exists at '{}'",
            destination_path.display()
        )));
    }

    tokio_fs::rename(&source_path, &destination_path)
        .await
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to move extension from '{}' to '{}': {}",
                source_path.display(),
                destination_path.display(),
                error
            ))
        })?;
    repository
        .source_store
        .move_record(source_scope, destination_scope, &extension_folder_name)
        .await?;

    tracing::info!(
        "Extension moved: {} from {} to {}",
        extension_folder_name,
        source,
        destination
    );
    Ok(())
}

fn resolve_move_dir<'a>(
    repository: &'a FileExtensionRepository,
    location: &str,
) -> Result<(&'a std::path::Path, ExtensionStoreScope), DomainError> {
    let scope = ExtensionStoreScope::from_location(location)?;
    Ok((repository.extension_dir_for_scope(scope), scope))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use serde_json::json;
    use tokio::fs;

    use tt_adapter_http::HttpClientPool;
    use tt_domain::errors::DomainError;
    use tt_ports::repositories::extension_repository::ExtensionRepository;

    use super::super::FileExtensionRepository;

    async fn setup_repo(root: &Path) -> (FileExtensionRepository, PathBuf, PathBuf, PathBuf) {
        let user_dir = root.join("local");
        let global_dir = root.join("global");
        let store_root = root.join("extension-sources");
        fs::create_dir_all(&user_dir).await.unwrap();
        fs::create_dir_all(&global_dir).await.unwrap();
        fs::create_dir_all(store_root.join("local")).await.unwrap();
        fs::create_dir_all(store_root.join("global")).await.unwrap();

        let repo = FileExtensionRepository::new(
            user_dir.clone(),
            global_dir.clone(),
            store_root.clone(),
            Arc::new(HttpClientPool::new("TauriTavern/test")),
        );
        (repo, user_dir, global_dir, store_root)
    }

    #[tokio::test]
    async fn move_extension_rejects_same_scope_invalid_scope_traversal_and_missing_source() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let (repo, user_dir, global_dir, store_root) = setup_repo(temp.path()).await;

        fs::create_dir_all(user_dir.join("demo")).await.unwrap();
        fs::write(user_dir.join("demo/manifest.json"), b"{}")
            .await
            .unwrap();
        fs::write(store_root.join("local/demo.json"), b"{}")
            .await
            .unwrap();

        // Same scope rejected
        for scope in ["local", "global"] {
            let err = repo
                .move_extension("third-party/demo", scope, scope)
                .await
                .expect_err("same source/destination scope must be rejected");
            assert!(matches!(err, DomainError::InvalidData(_)));
        }

        // Invalid scopes rejected
        for (source, destination) in [
            ("system", "global"),
            ("local", "system"),
            ("", "global"),
            ("local", "GLOBAL"),
        ] {
            let err = repo
                .move_extension("third-party/demo", source, destination)
                .await
                .expect_err("invalid scope must be rejected");
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "({source} -> {destination}) got {err:?}"
            );
        }

        // Traversal and malformed extension names rejected
        for bad_name in [
            "../escape",
            "third-party/../escape",
            "third-party/a/b",
            ".hidden",
            "..",
            "",
            "bad:name",
            "sub\\escape",
        ] {
            let err = repo
                .move_extension(bad_name, "local", "global")
                .await
                .expect_err("traversal/invalid name must be rejected");
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "{bad_name}: got {err:?}"
            );
        }

        // Missing source rejected with NotFound
        let err = repo
            .move_extension("third-party/does-not-exist", "local", "global")
            .await
            .expect_err("missing source must fail with NotFound");
        assert!(matches!(err, DomainError::NotFound(_)));

        // Existing source and store record remain untouched after all rejected attempts.
        assert!(user_dir.join("demo/manifest.json").is_file());
        assert!(!global_dir.join("demo").exists());
        assert!(store_root.join("local/demo.json").is_file());
    }

    #[tokio::test]
    async fn move_extension_rejects_destination_conflict_without_damaging_either_scope() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let (repo, user_dir, global_dir, store_root) = setup_repo(temp.path()).await;

        fs::create_dir_all(user_dir.join("clash")).await.unwrap();
        fs::create_dir_all(global_dir.join("clash")).await.unwrap();
        fs::write(user_dir.join("clash/data.txt"), b"local-copy")
            .await
            .unwrap();
        fs::write(global_dir.join("clash/data.txt"), b"global-copy")
            .await
            .unwrap();
        fs::write(
            store_root.join("local/clash.json"),
            b"{\"scope\":\"local\"}",
        )
        .await
        .unwrap();
        fs::write(
            store_root.join("global/clash.json"),
            b"{\"scope\":\"global\"}",
        )
        .await
        .unwrap();

        let err = repo
            .move_extension("third-party/clash", "local", "global")
            .await
            .expect_err("destination conflict must fail");
        assert!(matches!(err, DomainError::Conflict(_)));

        assert_eq!(
            fs::read(user_dir.join("clash/data.txt")).await.unwrap(),
            b"local-copy"
        );
        assert_eq!(
            fs::read(global_dir.join("clash/data.txt")).await.unwrap(),
            b"global-copy"
        );
        assert_eq!(
            fs::read(store_root.join("local/clash.json")).await.unwrap(),
            b"{\"scope\":\"local\"}"
        );
        assert_eq!(
            fs::read(store_root.join("global/clash.json"))
                .await
                .unwrap(),
            b"{\"scope\":\"global\"}"
        );
    }

    #[tokio::test]
    async fn move_extension_transfers_directory_and_source_store_record_both_ways() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let (repo, user_dir, global_dir, store_root) = setup_repo(temp.path()).await;

        fs::create_dir_all(user_dir.join("movable/sub"))
            .await
            .unwrap();
        fs::write(user_dir.join("movable/sub/index.js"), b"export default 1;")
            .await
            .unwrap();
        let metadata = serde_json::to_vec_pretty(&json!({
            "reference": "main",
            "remote_url": "https://example.test/org/movable",
            "installed_commit": "0123456789abcdef0123456789abcdef01234567"
        }))
        .unwrap();
        fs::write(store_root.join("local/movable.json"), &metadata)
            .await
            .unwrap();

        repo.move_extension("third-party/movable", "local", "global")
            .await
            .expect("move local -> global");
        assert!(!user_dir.join("movable").exists());
        assert_eq!(
            fs::read(global_dir.join("movable/sub/index.js"))
                .await
                .unwrap(),
            b"export default 1;"
        );
        assert!(!store_root.join("local/movable.json").exists());
        assert_eq!(
            fs::read(store_root.join("global/movable.json"))
                .await
                .unwrap(),
            metadata
        );

        repo.move_extension("movable", "global", "local")
            .await
            .expect("move global -> local");
        assert!(!global_dir.join("movable").exists());
        assert_eq!(
            fs::read(user_dir.join("movable/sub/index.js"))
                .await
                .unwrap(),
            b"export default 1;"
        );
        assert!(!store_root.join("global/movable.json").exists());
        assert_eq!(
            fs::read(store_root.join("local/movable.json"))
                .await
                .unwrap(),
            metadata
        );
    }
}
