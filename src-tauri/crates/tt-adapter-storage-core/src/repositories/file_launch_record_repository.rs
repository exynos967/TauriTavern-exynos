use std::path::{Path, PathBuf};

use tt_domain::errors::DomainError;
use tt_domain::models::safe_mode::LaunchRecord;

use crate::file_system::write_json_file_blocking;

pub struct FileLaunchRecordRepository {
    path: PathBuf,
}

impl FileLaunchRecordRepository {
    pub fn new(app_root: &Path) -> Self {
        Self {
            path: app_root.join("safe-mode.json"),
        }
    }

    pub fn load(&self) -> Result<LaunchRecord, DomainError> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                DomainError::InvalidData(format!("Invalid {}: {error}", self.path.display()))
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(LaunchRecord::default())
            }
            Err(error) => Err(DomainError::InternalError(format!(
                "Failed to read {}: {error}",
                self.path.display()
            ))),
        }
    }

    pub fn save(&self, record: &LaunchRecord) -> Result<(), DomainError> {
        write_json_file_blocking(&self.path, record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tt_domain::models::safe_mode::LaunchDecision;

    #[test]
    fn missing_safe_mode_file_returns_default_empty_record() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = FileLaunchRecordRepository::new(temp.path());

        let loaded = repo.load().expect("missing file should return default");
        assert_eq!(loaded, LaunchRecord::default());
        assert!(!temp.path().join("safe-mode.json").exists());
    }

    #[test]
    fn corrupt_json_returns_invalid_data_and_non_file_returns_internal_error() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let safe_mode_path = temp.path().join("safe-mode.json");
        std::fs::write(&safe_mode_path, b"{not valid json").expect("write corrupt json");

        let repo = FileLaunchRecordRepository::new(temp.path());
        let err = repo.load().expect_err("corrupt JSON must fail");
        assert!(matches!(err, DomainError::InvalidData(_)), "got: {err:?}");

        std::fs::remove_file(&safe_mode_path).expect("remove corrupt file");
        std::fs::create_dir(&safe_mode_path).expect("create directory collision");
        let dir_err = repo.load().expect_err("reading directory must fail");
        assert!(
            matches!(dir_err, DomainError::InternalError(_)),
            "got: {dir_err:?}"
        );
    }

    #[test]
    fn atomic_save_persists_overwrites_and_reads_back_consistently() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = FileLaunchRecordRepository::new(temp.path());

        let mut record = LaunchRecord::default();
        assert_eq!(record.register(1_000), LaunchDecision::Normal);
        assert_eq!(record.register(2_000), LaunchDecision::Normal);
        repo.save(&record).expect("save initial launch record");

        let reloaded = repo.load().expect("reload initial launch record");
        assert_eq!(reloaded, record);

        // Overwrite with rescue request and verify atomic replacement leaves no temp files.
        let mut updated = reloaded;
        updated.request();
        repo.save(&updated).expect("overwrite launch record");

        let mut loaded_after_overwrite = repo.load().expect("reload overwritten launch record");
        assert_eq!(loaded_after_overwrite, updated);
        assert_eq!(
            loaded_after_overwrite.register(3_000),
            LaunchDecision::Rescue
        );

        let entries: Vec<String> = std::fs::read_dir(temp.path())
            .expect("read app_root")
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["safe-mode.json"]);
    }
}
