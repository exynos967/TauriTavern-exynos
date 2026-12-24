use std::future::Future;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use bashkit::{DirEntry, FileSystem, FileSystemExt, FileType, Metadata};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tt_domain::errors::DomainError;
use tt_domain::models::agent::WorkspacePath;
use tt_ports::workspace_fs::{
    WorkspaceEntryKind, WorkspaceFs, WorkspaceMetadata, WorkspaceWriteGuard,
};

const MAX_READ_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_DIRECTORY_ENTRIES: usize = 4096;

type Mutation = JoinHandle<Result<(), DomainError>>;

pub(crate) struct WorkspaceFileSystem {
    files: Arc<dyn WorkspaceFs>,
    // A cancelled interpreter drops only its waiter. The task keeps the whole
    // storage operation (including its Run lock and publication) alive.
    mutation: Mutex<Option<Mutation>>,
}

impl WorkspaceFileSystem {
    pub(crate) fn new(files: Arc<dyn WorkspaceFs>) -> Self {
        Self {
            files,
            mutation: Mutex::new(None),
        }
    }

    pub(crate) async fn finish(&self) -> Result<(), DomainError> {
        join_current(&mut *self.mutation.lock().await).await
    }

    async fn mutate<F, Fut>(&self, operation: F) -> bashkit::Result<()>
    where
        F: FnOnce(Arc<dyn WorkspaceFs>) -> Fut + Send,
        Fut: Future<Output = Result<(), DomainError>> + Send + 'static,
    {
        let mut current = self.mutation.lock().await;
        // Joining before constructing the next owned buffer also bounds pending
        // writes when a script repeatedly interrupts a command with `timeout`.
        join_current(&mut current).await.map_err(file_error)?;
        *current = Some(tokio::spawn(operation(self.files.clone())));
        join_current(&mut current).await.map_err(file_error)
    }
}

async fn join_current(current: &mut Option<Mutation>) -> Result<(), DomainError> {
    if let Some(task) = current.as_mut() {
        // Await by reference so dropping this future leaves the handle in place.
        let result = task.await;
        *current = None;
        result.map_err(|error| {
            DomainError::InternalError(format!("Workspace shell file operation failed: {error}"))
        })??;
    }
    Ok(())
}

fn workspace_path(path: &Path) -> bashkit::Result<Option<WorkspacePath>> {
    let normalized = bashkit::normalize_path(path);
    let text = normalized
        .to_str()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "workspace path is not UTF-8"))?;
    if text.contains('\\') {
        return Err(Error::new(ErrorKind::InvalidInput, "use / in workspace paths").into());
    }
    // Bashkit paths are POSIX paths even on Windows; is_absolute() would reject
    // /output there, and no host-path resolution belongs in this bridge.
    let relative = text.trim_start_matches('/');
    if relative.is_empty() {
        Ok(None)
    } else {
        WorkspacePath::parse(relative).map(Some).map_err(file_error)
    }
}

fn entry_path(path: &Path) -> bashkit::Result<WorkspacePath> {
    workspace_path(path)?.ok_or_else(|| {
        Error::new(
            ErrorKind::PermissionDenied,
            "workspace root is not a file entry",
        )
        .into()
    })
}

fn file_error(error: DomainError) -> bashkit::Error {
    let kind = match &error {
        DomainError::NotFound(_) => ErrorKind::NotFound,
        DomainError::InvalidData(_) => ErrorKind::InvalidInput,
        DomainError::WorkspacePathIsDirectory { .. } => ErrorKind::IsADirectory,
        DomainError::WorkspaceAccessDenied { .. } => ErrorKind::PermissionDenied,
        DomainError::FileIo { source, .. } => source.kind(),
        DomainError::Cancelled(_) => ErrorKind::Interrupted,
        _ => ErrorKind::Other,
    };
    Error::new(kind, error).into()
}

fn metadata(value: WorkspaceMetadata) -> Metadata {
    let directory = value.kind == WorkspaceEntryKind::Directory;
    Metadata {
        file_type: if directory {
            FileType::Directory
        } else {
            FileType::File
        },
        size: value.bytes,
        // Display-only VFS modes; the supplied WorkspaceFs owns access policy.
        mode: if directory { 0o755 } else { 0o644 },
        // Bashkit requires timestamps. Epoch represents unavailable metadata,
        // including the synthetic workspace root; never invent a current time.
        modified: value.modified.unwrap_or(SystemTime::UNIX_EPOCH),
        created: value.created.unwrap_or(SystemTime::UNIX_EPOCH),
    }
}

fn unsupported(operation: &str) -> bashkit::Error {
    Error::new(
        ErrorKind::Unsupported,
        format!("{operation} is not supported in the workspace"),
    )
    .into()
}

impl FileSystemExt for WorkspaceFileSystem {}

#[async_trait]
impl FileSystem for WorkspaceFileSystem {
    async fn read_file(&self, path: &Path) -> bashkit::Result<Vec<u8>> {
        self.files
            .read_file(&entry_path(path)?, MAX_READ_BYTES)
            .await
            .map_err(file_error)
    }

    async fn write_file(&self, path: &Path, content: &[u8]) -> bashkit::Result<()> {
        let path = entry_path(path)?;
        self.mutate(|files| {
            let content = content.to_vec();
            async move {
                files
                    .write_file(&path, &content, WorkspaceWriteGuard::Unchecked)
                    .await
            }
        })
        .await
    }

    async fn append_file(&self, path: &Path, content: &[u8]) -> bashkit::Result<()> {
        let path = entry_path(path)?;
        self.mutate(|files| {
            let content = content.to_vec();
            async move { files.append_file(&path, &content).await }
        })
        .await
    }

    async fn mkdir(&self, path: &Path, recursive: bool) -> bashkit::Result<()> {
        let path = entry_path(path)?;
        self.mutate(|files| async move { files.create_dir(&path, recursive).await })
            .await
    }

    async fn remove(&self, path: &Path, recursive: bool) -> bashkit::Result<()> {
        let path = entry_path(path)?;
        self.mutate(|files| async move { files.remove(&path, recursive).await })
            .await
    }

    async fn stat(&self, path: &Path) -> bashkit::Result<Metadata> {
        self.files
            .metadata(workspace_path(path)?.as_ref())
            .await
            .map(metadata)
            .map_err(file_error)
    }

    async fn read_dir(&self, path: &Path) -> bashkit::Result<Vec<DirEntry>> {
        self.files
            .read_dir(workspace_path(path)?.as_ref(), MAX_DIRECTORY_ENTRIES)
            .await
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| DirEntry {
                        name: entry.path.as_str().rsplit('/').next().unwrap().to_owned(),
                        metadata: metadata(entry.metadata),
                    })
                    .collect()
            })
            .map_err(file_error)
    }

    async fn exists(&self, path: &Path) -> bashkit::Result<bool> {
        match self.files.metadata(workspace_path(path)?.as_ref()).await {
            Ok(_) => Ok(true),
            Err(DomainError::NotFound(_) | DomainError::WorkspaceAccessDenied { .. }) => Ok(false),
            Err(error) => Err(file_error(error)),
        }
    }

    async fn rename(&self, from: &Path, to: &Path) -> bashkit::Result<()> {
        let from = entry_path(from)?;
        let to = entry_path(to)?;
        self.mutate(|files| async move { files.rename(&from, &to).await })
            .await
    }

    async fn copy(&self, from: &Path, to: &Path) -> bashkit::Result<()> {
        let from = entry_path(from)?;
        let to = entry_path(to)?;
        self.mutate(|files| async move { files.copy_file(&from, &to).await })
            .await
    }

    async fn symlink(&self, _target: &Path, _link: &Path) -> bashkit::Result<()> {
        Err(unsupported("symlink"))
    }

    async fn read_link(&self, _path: &Path) -> bashkit::Result<PathBuf> {
        Err(unsupported("readlink"))
    }

    async fn chmod(&self, _path: &Path, _mode: u32) -> bashkit::Result<()> {
        Err(unsupported("chmod"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use tt_ports::workspace_fs::{WorkspaceAppendResult, WorkspaceDirectoryEntry};

    use super::*;

    #[derive(Default)]
    struct RecordingWorkspace {
        seen_paths: StdMutex<Vec<String>>,
    }

    impl RecordingWorkspace {
        fn take_seen(&self) -> Vec<String> {
            std::mem::take(&mut *self.seen_paths.lock().unwrap())
        }
    }

    #[async_trait]
    impl WorkspaceFs for RecordingWorkspace {
        async fn metadata(
            &self,
            path: Option<&WorkspacePath>,
        ) -> Result<WorkspaceMetadata, DomainError> {
            if let Some(path) = path {
                self.seen_paths
                    .lock()
                    .unwrap()
                    .push(path.as_str().to_owned());
                if !path.as_str().starts_with("scratch") {
                    return Err(DomainError::WorkspaceAccessDenied {
                        path: path.as_str().to_owned(),
                        operation: "stat",
                    });
                }
            }
            Ok(WorkspaceMetadata {
                kind: WorkspaceEntryKind::Directory,
                bytes: 0,
                modified: None,
                created: None,
            })
        }

        async fn read_file(&self, path: &WorkspacePath, _: usize) -> Result<Vec<u8>, DomainError> {
            self.seen_paths
                .lock()
                .unwrap()
                .push(path.as_str().to_owned());
            if !path.as_str().starts_with("scratch/") {
                return Err(DomainError::WorkspaceAccessDenied {
                    path: path.as_str().to_owned(),
                    operation: "read",
                });
            }
            Ok(b"ok".to_vec())
        }

        async fn write_file(
            &self,
            path: &WorkspacePath,
            _: &[u8],
            _: WorkspaceWriteGuard,
        ) -> Result<(), DomainError> {
            self.seen_paths
                .lock()
                .unwrap()
                .push(path.as_str().to_owned());
            Ok(())
        }

        async fn append_file(&self, path: &WorkspacePath, _: &[u8]) -> Result<(), DomainError> {
            self.seen_paths
                .lock()
                .unwrap()
                .push(path.as_str().to_owned());
            Ok(())
        }

        async fn append_text(
            &self,
            _: &WorkspacePath,
            _: &str,
        ) -> Result<WorkspaceAppendResult, DomainError> {
            unreachable!()
        }

        async fn read_dir(
            &self,
            _: Option<&WorkspacePath>,
            _: usize,
        ) -> Result<Vec<WorkspaceDirectoryEntry>, DomainError> {
            Ok(Vec::new())
        }

        async fn create_dir(&self, path: &WorkspacePath, _: bool) -> Result<(), DomainError> {
            self.seen_paths
                .lock()
                .unwrap()
                .push(path.as_str().to_owned());
            Ok(())
        }

        async fn remove(&self, path: &WorkspacePath, _: bool) -> Result<(), DomainError> {
            self.seen_paths
                .lock()
                .unwrap()
                .push(path.as_str().to_owned());
            Ok(())
        }

        async fn rename(
            &self,
            from: &WorkspacePath,
            to: &WorkspacePath,
        ) -> Result<(), DomainError> {
            self.seen_paths
                .lock()
                .unwrap()
                .push(format!("{}->{}", from.as_str(), to.as_str()));
            Ok(())
        }

        async fn copy_file(
            &self,
            from: &WorkspacePath,
            to: &WorkspacePath,
        ) -> Result<(), DomainError> {
            self.seen_paths
                .lock()
                .unwrap()
                .push(format!("{}->{}", from.as_str(), to.as_str()));
            Ok(())
        }
    }

    fn io_kind(error: bashkit::Error) -> ErrorKind {
        match error {
            bashkit::Error::Io(io_err) => io_err.kind(),
            other => panic!("expected bashkit::Error::Io, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn symlink_read_link_and_chmod_return_unsupported() {
        let backing = Arc::new(RecordingWorkspace::default());
        let fs = WorkspaceFileSystem::new(backing.clone());

        assert_eq!(
            io_kind(
                fs.symlink(Path::new("/scratch/a"), Path::new("/scratch/b"))
                    .await
                    .unwrap_err()
            ),
            ErrorKind::Unsupported
        );
        assert_eq!(
            io_kind(fs.read_link(Path::new("/scratch/b")).await.unwrap_err()),
            ErrorKind::Unsupported
        );
        assert_eq!(
            io_kind(fs.chmod(Path::new("/scratch/a"), 0o755).await.unwrap_err()),
            ErrorKind::Unsupported
        );
        assert!(backing.take_seen().is_empty());
    }

    #[tokio::test]
    async fn refuses_reading_writing_or_deleting_workspace_root() {
        let backing = Arc::new(RecordingWorkspace::default());
        let fs = WorkspaceFileSystem::new(backing.clone());

        for root in [Path::new("/"), Path::new("/../.."), Path::new("../../")] {
            assert_eq!(
                io_kind(fs.read_file(root).await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "read_file({root:?})"
            );
            assert_eq!(
                io_kind(fs.write_file(root, b"data").await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "write_file({root:?})"
            );
            assert_eq!(
                io_kind(fs.append_file(root, b"data").await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "append_file({root:?})"
            );
            assert_eq!(
                io_kind(fs.mkdir(root, true).await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "mkdir({root:?})"
            );
            assert_eq!(
                io_kind(fs.remove(root, true).await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "remove({root:?})"
            );
            assert_eq!(
                io_kind(fs.rename(root, Path::new("/scratch/x")).await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "rename from {root:?}"
            );
            assert_eq!(
                io_kind(fs.rename(Path::new("/scratch/x"), root).await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "rename to {root:?}"
            );
            assert_eq!(
                io_kind(fs.copy(root, Path::new("/scratch/x")).await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "copy from {root:?}"
            );
            assert_eq!(
                io_kind(fs.copy(Path::new("/scratch/x"), root).await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "copy to {root:?}"
            );
        }

        // stat on root is allowed and maps to WorkspaceFs::metadata(None).
        assert!(fs.stat(Path::new("/")).await.unwrap().file_type.is_dir());
        assert!(backing.take_seen().is_empty());
    }

    #[tokio::test]
    async fn rejects_backslashes_drive_prefixes_nul_and_contains_parent_traversal() {
        let backing = Arc::new(RecordingWorkspace::default());
        let fs = WorkspaceFileSystem::new(backing.clone());

        #[cfg(not(windows))]
        for bad_backslash in [Path::new(r"scratch\file.txt"), Path::new(r"/a\b")] {
            assert_eq!(
                io_kind(fs.read_file(bad_backslash).await.unwrap_err()),
                ErrorKind::InvalidInput,
                "read_file({bad_backslash:?})"
            );
            assert_eq!(
                io_kind(fs.write_file(bad_backslash, b"x").await.unwrap_err()),
                ErrorKind::InvalidInput,
                "write_file({bad_backslash:?})"
            );
            assert_eq!(
                io_kind(fs.stat(bad_backslash).await.unwrap_err()),
                ErrorKind::InvalidInput,
                "stat({bad_backslash:?})"
            );
        }

        for bad_domain_path in [Path::new("/C:/Windows/win.ini"), Path::new("/scratch/a\0b")] {
            assert_eq!(
                io_kind(fs.read_file(bad_domain_path).await.unwrap_err()),
                ErrorKind::InvalidInput,
                "read_file({bad_domain_path:?})"
            );
        }
        assert!(backing.take_seen().is_empty());

        // `../../` traversal cannot escape the virtual workspace root: bashkit clamps `..` at
        // `/` and only canonical relative WorkspacePaths (never containing `..`) reach WorkspaceFs,
        // where paths outside allowed roots are denied as PermissionDenied / exists=false.
        for traversal in [
            Path::new("../../etc/passwd"),
            Path::new("/scratch/../../etc/passwd"),
        ] {
            assert_eq!(
                io_kind(fs.read_file(traversal).await.unwrap_err()),
                ErrorKind::PermissionDenied,
                "read_file({traversal:?})"
            );
            assert!(
                !fs.exists(traversal).await.unwrap(),
                "exists({traversal:?}) should report false for denied virtual path"
            );
        }
        let seen = backing.take_seen();
        assert_eq!(seen, vec!["etc/passwd"; 4]);
        assert!(seen.iter().all(|path| !path.contains("..")));

        // Traversal back to an allowed workspace path resolves cleanly inside the virtual root.
        assert_eq!(
            fs.read_file(Path::new("/scratch/sub/../note.txt"))
                .await
                .unwrap(),
            b"ok"
        );
        assert_eq!(backing.take_seen(), vec!["scratch/note.txt"]);
    }
}
