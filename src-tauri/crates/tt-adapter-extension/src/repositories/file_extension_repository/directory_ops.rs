use std::fs;
use std::path::{Path, PathBuf};

use tt_domain::errors::DomainError;
use uuid::Uuid;

pub(super) fn cleanup_orphaned_staging_directory(parent: &Path) -> usize {
    let Ok(entries) = fs::read_dir(parent) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let valid_uuid = |value: &str| Uuid::parse_str(value).is_ok();
        let candidate = [
            ".tmp-extension-install-",
            ".tmp-extension-migration-",
            ".tmp-extension-backup-",
            ".extension-update-",
            ".extension-install-",
        ]
        .iter()
        .any(|prefix| name.strip_prefix(prefix).is_some_and(valid_uuid))
            || name.strip_prefix(".backup-").is_some_and(|suffix| {
                suffix.len() > 36
                    && suffix.as_bytes().get(suffix.len() - 37) == Some(&b'-')
                    && valid_uuid(&suffix[suffix.len() - 36..])
            });
        if !candidate {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_dir() {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => removed += 1,
            Err(error) => tracing::warn!(
                "Failed to remove orphaned extension staging directory '{}': {error}",
                path.display()
            ),
        }
    }
    removed
}

pub(super) fn create_temp_directory(parent: &Path, prefix: &str) -> Result<PathBuf, DomainError> {
    let candidate = parent.join(format!(".{prefix}-{}", Uuid::new_v4().simple()));
    fs::create_dir(&candidate).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to create extension staging directory '{}': {error}",
            candidate.display()
        ))
    })?;
    Ok(candidate)
}

pub(super) fn cleanup_temp_directory(path: &Path) {
    let _ = fs::remove_dir_all(path);
}

pub(super) fn replace_directory(source: &Path, destination: &Path) -> Result<(), DomainError> {
    let backup_path =
        destination.with_file_name(format!(".tmp-extension-backup-{}", Uuid::new_v4().simple()));

    fs::rename(destination, &backup_path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to stage existing extension '{}' for replacement: {error}",
            destination.display()
        ))
    })?;

    if let Err(error) = fs::rename(source, destination) {
        let _ = fs::rename(&backup_path, destination);
        return Err(DomainError::InternalError(format!(
            "Failed to activate extension '{}': {error}",
            destination.display()
        )));
    }

    if let Err(error) = fs::remove_dir_all(&backup_path) {
        tracing::warn!(
            "Failed to remove extension backup directory '{}': {error}",
            backup_path.display()
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::cleanup_orphaned_staging_directory;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn removes_only_uuid_staging_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let uuid = Uuid::new_v4();
        let names = [
            format!(".tmp-extension-install-{uuid}"),
            format!(".tmp-extension-migration-{}", uuid.simple()),
            format!(".tmp-extension-backup-{uuid}"),
            format!(".extension-update-{uuid}"),
            format!(".backup-demo-{uuid}"),
        ];
        for name in &names {
            fs::create_dir(root.join(name)).unwrap();
        }
        for name in [
            ".git",
            "regular",
            ".hidden",
            ".extension-update-invalid",
            ".tmp-extension-install-nope",
        ] {
            fs::create_dir(root.join(name)).unwrap();
        }
        assert_eq!(cleanup_orphaned_staging_directory(root), names.len());
        for name in names {
            assert!(!root.join(name).exists());
        }
        for name in [
            ".git",
            "regular",
            ".hidden",
            ".extension-update-invalid",
            ".tmp-extension-install-nope",
        ] {
            assert!(root.join(name).is_dir());
        }
    }
}
