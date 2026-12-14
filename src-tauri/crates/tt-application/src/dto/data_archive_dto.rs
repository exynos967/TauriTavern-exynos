use serde::Serialize;

use tt_domain::models::data_archive::DataArchiveLocalMutationSummary;

pub const DATA_ARCHIVE_STATE_PENDING: &str = "pending";
pub const DATA_ARCHIVE_STATE_RUNNING: &str = "running";
pub const DATA_ARCHIVE_STATE_COMPLETED: &str = "completed";
pub const DATA_ARCHIVE_STATE_FAILED: &str = "failed";
pub const DATA_ARCHIVE_STATE_CANCELLED: &str = "cancelled";

pub const DATA_ARCHIVE_KIND_IMPORT: &str = "import";
pub const DATA_ARCHIVE_KIND_EXPORT: &str = "export";

pub const DATA_ARCHIVE_ARTIFACT_AVAILABLE: &str = "available";
pub const DATA_ARCHIVE_ARTIFACT_DISPOSED: &str = "disposed";

#[derive(Debug, Clone, Serialize)]
pub struct DataArchiveJobResult {
    pub source_users: Vec<String>,
    pub target_user: Option<String>,
    pub file_name: Option<String>,
    pub archive_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_state: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DataArchiveLocalMutationSummaryDto {
    pub files_written: usize,
    pub bytes_written: u64,
    #[serde(skip_serializing_if = "is_false")]
    pub target_changed: bool,
}

impl From<DataArchiveLocalMutationSummary> for DataArchiveLocalMutationSummaryDto {
    fn from(summary: DataArchiveLocalMutationSummary) -> Self {
        Self {
            files_written: summary.files_written,
            bytes_written: summary.bytes_written,
            target_changed: summary.target_changed,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DataArchiveJobStatus {
    pub job_id: String,
    pub kind: String,
    pub state: String,
    pub stage: String,
    pub progress_percent: f32,
    pub message: String,
    pub result: Option<DataArchiveJobResult>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_applied: Option<DataArchiveLocalMutationSummaryDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconcile_error: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserBackupArchiveResult {
    pub file_name: String,
    pub archive_path: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}
