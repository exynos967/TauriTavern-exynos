use async_trait::async_trait;
use chrono::Utc;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};
use tauri::AppHandle;
use tauri::Manager;
use uuid::Uuid;

use crate::infrastructure::paths::RuntimePaths;
use tt_adapter_media::persona_cards::migrate_personas;
use tt_adapter_storage_core::file_system::DataDirectory;
use tt_adapter_storage_core::validate_user_settings_blocking;
use tt_adapter_storage_userdata::SqliteAgentRepository;
use tt_domain::errors::DomainError;
use tt_ports::data_archive::{
    DataArchiveFileGateway, ExportArchiveExecutionRequest, ImportArchiveExecutionRequest,
    UserBackupArchiveExecutionRequest, UserBackupArchiveTarget,
};

const EXPORT_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// Runs on an archive's staged files: settings the app could not load never replace the target's.
pub(crate) fn prepare_imported_user_data(
    staged_root: &Path,
    target_root: &Path,
) -> Result<(), DomainError> {
    let staged = DataDirectory::new(staged_root.to_path_buf());
    let target = DataDirectory::new(target_root.to_path_buf());
    validate_user_settings_blocking(staged.default_user())?;
    migrate_personas(staged.default_user(), target.default_user())?;
    let staged_agent_workspaces = staged.root().join("_tauritavern").join("agent-workspaces");
    SqliteAgentRepository::strip_prompt_snapshots_in_dir(&staged_agent_workspaces)
}

pub(crate) struct TauriDataArchiveFileGateway {
    app_handle: AppHandle,
}

impl TauriDataArchiveFileGateway {
    pub(crate) fn new(app_handle: AppHandle) -> Self {
        Self { app_handle }
    }
}

#[async_trait]
impl DataArchiveFileGateway for TauriDataArchiveFileGateway {
    fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
        let incoming_dir = self
            .app_handle
            .state::<RuntimePaths>()
            .archive_imports_root
            .join("incoming");
        fs::create_dir_all(&incoming_dir).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create import staging directory {}: {}",
                incoming_dir.display(),
                error
            ))
        })?;

        Ok(incoming_dir.join(format!(
            "tauritavern-import-{}.archive",
            Uuid::new_v4().simple()
        )))
    }

    fn prepare_import_archive(
        &self,
        archive_path: &Path,
        archive_is_temporary: bool,
        job_id: &str,
    ) -> Result<ImportArchiveExecutionRequest, DomainError> {
        if !archive_path.is_file() {
            return Err(DomainError::InvalidData(format!(
                "Archive file does not exist: {}",
                archive_path.display()
            )));
        }

        let runtime_paths = self.app_handle.state::<RuntimePaths>();
        let imports_root = runtime_paths.archive_imports_root.clone();
        fs::create_dir_all(&imports_root).map_err(|error| {
            DomainError::InternalError(format!("Failed to create job root: {}", error))
        })?;

        let workspace_root = imports_root.join(job_id);
        fs::create_dir_all(&workspace_root).map_err(|error| {
            DomainError::InternalError(format!("Failed to create job workspace: {}", error))
        })?;

        let archive_path = match prepare_import_archive_path(
            archive_path,
            &workspace_root,
            archive_is_temporary,
        ) {
            Ok(archive_path) => archive_path,
            Err(error) => {
                cleanup_directory(&workspace_root);
                return Err(error);
            }
        };

        Ok(ImportArchiveExecutionRequest {
            data_root: runtime_paths.data_root.clone(),
            archive_path,
            workspace_root,
        })
    }

    fn prepare_export_archive(
        &self,
        job_id: &str,
        protected_paths: &[PathBuf],
    ) -> Result<ExportArchiveExecutionRequest, DomainError> {
        let runtime_paths = self.app_handle.state::<RuntimePaths>();
        let export_root = runtime_paths.archive_exports_root.clone();
        fs::create_dir_all(&export_root).map_err(|error| {
            DomainError::InternalError(format!("Failed to create export directory: {}", error))
        })?;
        cleanup_stale_exports(&export_root, protected_paths);
        let file_name = default_export_file_name();

        Ok(ExportArchiveExecutionRequest {
            data_root: runtime_paths.data_root.clone(),
            output_path: export_root.join(full_export_staging_file_name(job_id)),
            file_name,
        })
    }

    fn prepare_user_backup_archive(
        &self,
        handle: &str,
        include_secrets: bool,
        protected_paths: &[PathBuf],
    ) -> Result<UserBackupArchiveTarget, DomainError> {
        let runtime_paths = self.app_handle.state::<RuntimePaths>();
        let export_root = runtime_paths.archive_exports_root.clone();
        fs::create_dir_all(&export_root).map_err(|error| {
            DomainError::InternalError(format!("Failed to create export directory: {}", error))
        })?;
        cleanup_stale_exports(&export_root, protected_paths);

        let (handle, user_root) = resolve_user_backup_root(&runtime_paths.data_root, handle)?;
        let file_name = default_user_backup_file_name(&handle);
        let output_path = export_root.join(format!(
            ".user-backup-{}-{}",
            Uuid::new_v4().simple(),
            file_name
        ));

        Ok(UserBackupArchiveTarget {
            file_name,
            request: UserBackupArchiveExecutionRequest {
                user_root,
                output_path,
                include_secrets,
            },
        })
    }

    fn cleanup_directory(&self, path: &Path) {
        cleanup_directory(path);
    }

    fn cleanup_export(&self, archive_path: &Path) -> Result<(), DomainError> {
        fs::remove_file(archive_path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                DomainError::NotFound(format!(
                    "Export archive file not found: {}",
                    archive_path.display()
                ))
            } else {
                DomainError::InternalError(format!(
                    "Failed to cleanup export archive {}: {}",
                    archive_path.display(),
                    error
                ))
            }
        })
    }

    async fn initialize_data_root(&self, data_root: &Path) -> Result<(), DomainError> {
        DataDirectory::new(data_root.to_path_buf())
            .initialize()
            .await
    }
}

fn resolve_user_backup_root(
    data_root: &Path,
    handle: &str,
) -> Result<(String, PathBuf), DomainError> {
    let handle = handle.trim();
    if handle.is_empty() {
        return Err(DomainError::InvalidData(
            "User handle is required for backup".to_string(),
        ));
    }

    if handle.contains('/') || handle.contains('\\') {
        return Err(DomainError::InvalidData(format!(
            "Invalid user handle for backup: {}",
            handle
        )));
    }

    let mut components = Path::new(handle).components();
    let component = components.next();
    if !matches!(component, Some(Component::Normal(_))) || components.next().is_some() {
        return Err(DomainError::InvalidData(format!(
            "Invalid user handle for backup: {}",
            handle
        )));
    }

    let user_root = data_root.join(handle);
    if !user_root.is_dir() {
        return Err(DomainError::NotFound(format!(
            "User directory not found: {}",
            handle
        )));
    }

    Ok((handle.to_string(), user_root))
}

fn default_export_file_name() -> String {
    format!(
        "tauritavern-data-{}.zip",
        Utc::now().format("%Y%m%d-%H%M%S")
    )
}

fn default_user_backup_file_name(handle: &str) -> String {
    format!("{}-{}.zip", handle, Utc::now().format("%Y%m%d-%H%M%S"))
}

fn full_export_staging_file_name(job_id: &str) -> String {
    format!("export-{}.zip", job_id)
}

fn prepare_import_archive_path(
    source_archive_path: &Path,
    workspace_root: &Path,
    archive_is_temporary: bool,
) -> Result<PathBuf, DomainError> {
    if !archive_is_temporary {
        return Ok(source_archive_path.to_path_buf());
    }

    let staged_archive_path = workspace_root.join("import.archive");
    if fs::rename(source_archive_path, &staged_archive_path).is_ok() {
        return Ok(staged_archive_path);
    }

    fs::copy(source_archive_path, &staged_archive_path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to copy temporary archive to job workspace: {}",
            error
        ))
    })?;

    if let Err(remove_error) = fs::remove_file(source_archive_path)
        && remove_error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            "Failed to remove temporary source archive {}: {}",
            source_archive_path.display(),
            remove_error
        );
    }

    Ok(staged_archive_path)
}

fn cleanup_directory(path: &Path) {
    if let Err(error) = fs::remove_dir_all(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("Failed to cleanup directory {}: {}", path.display(), error);
    }
}

fn cleanup_stale_exports(export_root: &Path, protected_paths: &[PathBuf]) {
    let Ok(entries) = fs::read_dir(export_root) else {
        return;
    };

    let now = SystemTime::now();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if protected_paths.iter().any(|protected| protected == &path) {
            continue;
        }

        let Ok(metadata) = entry.metadata() else {
            continue;
        };

        let Ok(modified) = metadata.modified() else {
            continue;
        };

        let Ok(age) = now.duration_since(modified) else {
            continue;
        };

        if age <= EXPORT_RETENTION {
            continue;
        }

        if let Err(error) = fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                "Failed to remove stale export {}: {}",
                path.display(),
                error
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    fn make_stale(path: &Path) {
        fs::File::options()
            .write(true)
            .open(path)
            .expect("open export")
            .set_modified(SystemTime::now() - EXPORT_RETENTION - Duration::from_secs(1))
            .expect("set file mtime");
    }

    #[test]
    fn cleanup_stale_exports_keeps_protected_active_artifact() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let protected = temp.path().join("export-active.zip");
        let stale = temp.path().join("export-stale.zip");
        fs::write(&protected, b"active").expect("write protected export");
        fs::write(&stale, b"stale").expect("write stale export");
        make_stale(&protected);
        make_stale(&stale);

        cleanup_stale_exports(temp.path(), std::slice::from_ref(&protected));

        assert!(protected.is_file());
        assert!(!stale.exists());
    }

    #[test]
    fn resolve_user_backup_root_validates_handle_and_existing_directory() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let alice_dir = temp.path().join("alice");
        fs::create_dir(&alice_dir).expect("create alice user directory");
        let file_not_dir = temp.path().join("plain-file");
        fs::write(&file_not_dir, b"not a dir").expect("write regular file");

        for invalid_handle in [
            "",
            "   \t\n ",
            ".",
            "..",
            "alice/bob",
            "alice\\bob",
            "/alice",
            "\\alice",
            "../alice",
            "./alice",
        ] {
            let err = resolve_user_backup_root(temp.path(), invalid_handle)
                .expect_err(&format!("invalid handle `{invalid_handle}` must fail"));
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "expected InvalidData for `{invalid_handle}`, got: {err:?}"
            );
        }

        for missing_or_file in ["nonexistent-user", "plain-file"] {
            let err = resolve_user_backup_root(temp.path(), missing_or_file)
                .expect_err(&format!("`{missing_or_file}` must fail as NotFound"));
            assert!(
                matches!(err, DomainError::NotFound(_)),
                "expected NotFound for `{missing_or_file}`, got: {err:?}"
            );
        }

        let (handle, user_root) =
            resolve_user_backup_root(temp.path(), "  alice  ").expect("valid existing directory");
        assert_eq!(handle, "alice");
        assert_eq!(user_root, alice_dir);
    }

    #[test]
    fn prepare_import_archive_path_moves_temporary_archive_and_preserves_user_archive() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let workspace = temp.path().join("workspace");
        fs::create_dir(&workspace).expect("create workspace dir");

        // Non-temporary user archive stays in place and nothing is written into workspace.
        let user_archive = temp.path().join("user-backup.zip");
        fs::write(&user_archive, b"user-archive-bytes").expect("write user archive");
        let resolved_user = prepare_import_archive_path(&user_archive, &workspace, false)
            .expect("prepare non-temporary archive");
        assert_eq!(resolved_user, user_archive);
        assert_eq!(
            fs::read(&user_archive).expect("read original user archive"),
            b"user-archive-bytes"
        );
        assert!(!workspace.join("import.archive").exists());

        // Temporary archive is moved into workspace/import.archive and removed from source.
        let temp_archive = temp.path().join("incoming-temp.archive");
        fs::write(&temp_archive, b"temp-archive-bytes").expect("write temp archive");
        let staged = prepare_import_archive_path(&temp_archive, &workspace, true)
            .expect("prepare temporary archive");
        assert_eq!(staged, workspace.join("import.archive"));
        assert!(!temp_archive.exists());
        assert_eq!(
            fs::read(&staged).expect("read staged archive"),
            b"temp-archive-bytes"
        );

        // Missing temporary source returns InternalError when both rename and copy fail.
        let missing_workspace = temp.path().join("workspace-missing");
        fs::create_dir(&missing_workspace).expect("create missing workspace dir");
        let err = prepare_import_archive_path(
            &temp.path().join("does-not-exist.archive"),
            &missing_workspace,
            true,
        )
        .expect_err("missing temporary archive must fail");
        assert!(
            matches!(err, DomainError::InternalError(_)),
            "unexpected error: {err:?}"
        );
        assert!(!missing_workspace.join("import.archive").exists());
    }

    #[test]
    fn prepare_imported_user_data_strips_staged_agent_prompt_snapshots() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let staged_root = temp.path().join("staged");
        let target_root = temp.path().join("target");
        let snapshot_path = staged_root
            .join("_tauritavern/agent-workspaces/sessions/s1/runs/r1/input/prompt_snapshot.json");
        fs::create_dir_all(staged_root.join("default-user")).unwrap();
        fs::create_dir_all(target_root.join("default-user")).unwrap();
        fs::create_dir_all(snapshot_path.parent().unwrap()).unwrap();
        fs::write(
            &snapshot_path,
            r#"{"chatCompletionPayload":{"model":"m","messages":[{"role":"user","content":"hi"}]}}"#,
        )
        .unwrap();

        prepare_imported_user_data(&staged_root, &target_root)
            .expect("prepare_imported_user_data strips staged snapshots");

        let stripped: serde_json::Value =
            serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
        assert_eq!(stripped["chatCompletionPayload"]["model"], "m");
        assert!(stripped["chatCompletionPayload"].get("messages").is_none());
    }
}
