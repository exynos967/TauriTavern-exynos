use serde::{Serialize, de::DeserializeOwned};
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tokio::fs::{self as tokio_fs, create_dir_all};
use tokio::io as tokio_io;
use tt_domain::errors::DomainError;
use uuid::Uuid;

/// Represents the application data directory structure
pub struct DataDirectory {
    root: PathBuf,
    default_user: PathBuf,
    tauritavern: PathBuf,
    agent_workspaces: PathBuf,
    extension_sources: PathBuf,
    local_extension_sources: PathBuf,
    global_extension_sources: PathBuf,
    global_extensions: PathBuf,
    characters: PathBuf,
    chats: PathBuf,
    settings: PathBuf,
    user_data: PathBuf,
    default_avatar: PathBuf,
    groups: PathBuf,
    group_chats: PathBuf,
    backups: PathBuf,
}

impl DataDirectory {
    /// Create a new DataDirectory instance
    pub fn new(root: PathBuf) -> Self {
        let default_user = root.join("default-user");
        let tauritavern = root.join("_tauritavern");
        let agent_workspaces = tauritavern.join("agent-workspaces");
        let extension_sources = tauritavern.join("extension-sources");
        let local_extension_sources = extension_sources.join("local");
        let global_extension_sources = extension_sources.join("global");
        let global_extensions = root.join("extensions").join("third-party");
        let characters = default_user.join("characters");
        let chats = default_user.join("chats");
        let settings = default_user.clone();
        let user_data = default_user.clone();
        let default_avatar = default_user
            .join("characters")
            .join("default_Seraphina.png");
        let groups = default_user.join("groups");
        let group_chats = default_user.join("group chats");
        let backups = default_user.join("backups");

        Self {
            root,
            default_user,
            tauritavern,
            agent_workspaces,
            extension_sources,
            local_extension_sources,
            global_extension_sources,
            global_extensions,
            characters,
            chats,
            settings,
            user_data,
            default_avatar,
            groups,
            group_chats,
            backups,
        }
    }

    /// Initialize the data directory structure
    pub async fn initialize(&self) -> Result<(), DomainError> {
        tracing::debug!("Initializing data directory at: {:?}", self.root);

        let paths = vec![
            self.root.clone(),
            self.default_user.clone(),
            self.tauritavern.clone(),
            self.extension_sources.clone(),
            self.local_extension_sources.clone(),
            self.global_extension_sources.clone(),
            self.global_extensions.clone(),
        ];
        let default_user = self.default_user.clone();

        tokio::task::spawn_blocking(move || {
            for path in paths {
                create_directory_blocking(&path)?;
            }

            // Create default user subdirectories
            const DEFAULT_USER_DIRS: &[&str] = &[
                "characters",
                "chats",
                "User Avatars",
                "backgrounds",
                "thumbnails",
                "thumbnails/bg",
                "thumbnails/avatar",
                "thumbnails/persona",
                "worlds",
                "user",
                "user/images",
                "groups",
                "group chats",
                "backups",
                "OpenAI Settings",
                "themes",
                "movingUI",
                "extensions",
                "QuickReplies",
                "assets",
                "user/workflows",
                "user/files",
                "vectors",
                "reasoning",
            ];

            for dir in DEFAULT_USER_DIRS {
                create_directory_blocking(&default_user.join(dir))?;
            }

            Ok::<(), DomainError>(())
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Directory initialization task failed: {error}"))
        })??;

        tracing::debug!("Data directory initialized successfully");
        Ok(())
    }

    /// Get the default user directory
    pub fn default_user(&self) -> &Path {
        &self.default_user
    }

    /// Get the data root directory
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Get the agent workspaces directory
    pub fn agent_workspaces(&self) -> &Path {
        &self.agent_workspaces
    }

    /// Get the extension source state root directory
    pub fn extension_sources(&self) -> &Path {
        &self.extension_sources
    }

    /// Get the global third-party extensions directory
    pub fn global_extensions(&self) -> &Path {
        &self.global_extensions
    }

    /// Get the characters directory
    pub fn characters(&self) -> &Path {
        &self.characters
    }

    /// Get the chats directory
    pub fn chats(&self) -> &Path {
        &self.chats
    }

    /// Get the settings directory
    pub fn settings(&self) -> &Path {
        &self.settings
    }

    /// Get the user data directory
    pub fn user_data(&self) -> &Path {
        &self.user_data
    }

    /// Get the default avatar path
    pub fn default_avatar(&self) -> &Path {
        &self.default_avatar
    }

    /// Get the groups directory
    pub fn groups(&self) -> &Path {
        &self.groups
    }

    /// Get the group chats directory
    pub fn group_chats(&self) -> &Path {
        &self.group_chats
    }

    /// Get the chat backups directory
    pub fn backups(&self) -> &Path {
        &self.backups
    }
}

/// Read a JSON file and deserialize it
///
/// File I/O and UTF-8 validation run together on Tokio's blocking pool.
pub async fn read_json_file<T: DeserializeOwned>(path: &Path) -> Result<T, DomainError> {
    tracing::debug!("Reading JSON file: {:?}", path);

    let read_path = path.to_owned();
    let contents = tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(&read_path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                DomainError::NotFound(format!("File not found: {}", read_path.display()))
            } else {
                DomainError::InternalError(format!(
                    "Failed to read {}: {error}",
                    read_path.display()
                ))
            }
        })?;
        String::from_utf8(bytes).map_err(|error| {
            DomainError::InvalidData(format!("Invalid UTF-8 in {}: {error}", read_path.display()))
        })
    })
    .await
    .map_err(|error| {
        DomainError::InternalError(format!(
            "JSON read task failed for {}: {error}",
            path.display()
        ))
    })??;

    serde_json::from_str(&contents).map_err(|error| {
        DomainError::InvalidData(format!("Invalid JSON in {}: {error}", path.display()))
    })
}

/// SillyTavern's `generateTimestamp()` in local time.
pub const BACKUP_TIMESTAMP_FORMAT: &str = "%Y%m%d-%H%M%S";

/// Why a replaced file is kept, which names the copy beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptOriginal {
    Corrupt,
    SafeMode,
}

impl KeptOriginal {
    fn path_beside(self, path: &Path) -> PathBuf {
        let suffix = match self {
            Self::Corrupt => format!("corrupt-{}", Uuid::new_v4()),
            Self::SafeMode => format!(
                "safe-mode-{}",
                chrono::Local::now().format(BACKUP_TIMESTAMP_FORMAT)
            ),
        };
        let mut name = path.file_name().expect("a file path").to_owned();
        name.push(".");
        name.push(suffix);
        path.with_file_name(name)
    }
}

/// Publishes `bytes` at `path` unless the file already holds them.
pub fn persist_changed_blocking(path: &Path, bytes: &[u8]) -> Result<(), DomainError> {
    if read_stored_blocking(path)?.as_deref() != Some(bytes) {
        persist_bytes_file_blocking(path, bytes)?;
    }
    Ok(())
}

/// Publishes `bytes` at `path` like [`persist_changed_blocking`], first keeping a copy of the
/// file it replaces, and returns the copy. `path` always holds a whole file, so a failure
/// leaves the original in place.
pub fn replace_keeping_original_blocking(
    path: &Path,
    kept: KeptOriginal,
    bytes: &[u8],
) -> Result<Option<PathBuf>, DomainError> {
    let kept = match read_stored_blocking(path)? {
        Some(original) if original == bytes => return Ok(None),
        Some(original) => {
            let kept = kept.path_beside(path);
            persist_bytes_file_blocking(&kept, &original)?;
            Some(kept)
        }
        None => None,
    };
    persist_bytes_file_blocking(path, bytes)?;
    Ok(kept)
}

fn read_stored_blocking(path: &Path) -> Result<Option<Vec<u8>>, DomainError> {
    match std::fs::read(path) {
        Ok(stored) => Ok(Some(stored)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to read {}: {error}",
            path.display()
        ))),
    }
}

/// Generate a unique temporary file path adjacent to `target_path`.
///
/// The bounded, target-independent file name remains valid even when the target
/// already uses the full file-system component length.
pub fn unique_temp_path(target_path: &Path) -> PathBuf {
    target_path.with_file_name(format!(".tauritavern-{}.tmp", Uuid::new_v4().simple()))
}

async fn optional_metadata(path: &Path) -> Result<Option<std::fs::Metadata>, DomainError> {
    match tokio_fs::symlink_metadata(path).await {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to read file metadata {:?}: {}",
            path, error
        ))),
    }
}

struct CopyFileNoReplaceError {
    error: std::io::Error,
    target_created: bool,
}

async fn copy_file_no_replace(
    source_path: &Path,
    target_path: &Path,
) -> Result<(), CopyFileNoReplaceError> {
    let mut source =
        tokio_fs::File::open(source_path)
            .await
            .map_err(|error| CopyFileNoReplaceError {
                error,
                target_created: false,
            })?;
    let mut target = tokio_fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target_path)
        .await
        .map_err(|error| CopyFileNoReplaceError {
            error,
            target_created: false,
        })?;
    tokio_io::copy(&mut source, &mut target)
        .await
        .map_err(|error| CopyFileNoReplaceError {
            error,
            target_created: true,
        })?;
    Ok(())
}

/// Move a file without replacing an existing target.
///
/// The operation uses `rename` first and falls back to copy/remove when the
/// storage backend cannot provide reliable rename semantics, which is common on
/// Android external app storage. Ambiguous post-error states fail fast.
pub async fn move_file_no_replace_with_fallback(
    source_path: &Path,
    target_path: &Path,
) -> Result<(), DomainError> {
    let Some(source_metadata) = optional_metadata(source_path).await? else {
        return Err(DomainError::NotFound(format!(
            "Source file not found: {}",
            source_path.display()
        )));
    };
    if !source_metadata.is_file() {
        return Err(DomainError::InvalidData(format!(
            "Source path is not a file: {}",
            source_path.display()
        )));
    }
    if optional_metadata(target_path).await?.is_some() {
        return Err(DomainError::InvalidData(format!(
            "Target file already exists: {}",
            target_path.display()
        )));
    }

    if let Some(parent) = target_path.parent() {
        create_dir_all(parent).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create target parent directory {:?}: {}",
                parent, error
            ))
        })?;
    }

    match tokio_fs::rename(source_path, target_path).await {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            let source_after = optional_metadata(source_path).await?;
            let target_after = optional_metadata(target_path).await?;

            match (source_after, target_after) {
                (None, Some(target_metadata)) if target_metadata.is_file() => {
                    tracing::warn!(
                        "Rename reported an error after moving file {:?} -> {:?}: {}",
                        source_path,
                        target_path,
                        rename_error
                    );
                    Ok(())
                }
                (Some(source_metadata), None) if source_metadata.is_file() => {
                    tracing::warn!(
                        "Rename failed while moving file {:?} -> {:?}: {}. Falling back to copy/remove.",
                        source_path,
                        target_path,
                        rename_error
                    );
                    if let Err(copy_error) = copy_file_no_replace(source_path, target_path).await {
                        if !copy_error.target_created {
                            return Err(DomainError::InternalError(format!(
                                "Failed to move file {:?} -> {:?}. Rename error: {}. Copy fallback error: {}",
                                source_path, target_path, rename_error, copy_error.error
                            )));
                        }

                        return Err(match tokio_fs::remove_file(target_path).await {
                            Ok(()) => DomainError::InternalError(format!(
                                "Failed to move file {:?} -> {:?}. Rename error: {}. Copy fallback error: {}",
                                source_path, target_path, rename_error, copy_error.error
                            )),
                            Err(cleanup_error)
                                if cleanup_error.kind() == std::io::ErrorKind::NotFound =>
                            {
                                DomainError::InternalError(format!(
                                    "Failed to move file {:?} -> {:?}. Rename error: {}. Copy fallback error: {}",
                                    source_path, target_path, rename_error, copy_error.error
                                ))
                            }
                            Err(cleanup_error) => DomainError::InternalError(format!(
                                "Failed to move file {:?} -> {:?}. Rename error: {}. Copy fallback error: {}. Failed to remove partial target: {}",
                                source_path,
                                target_path,
                                rename_error,
                                copy_error.error,
                                cleanup_error
                            )),
                        });
                    }

                    match tokio_fs::remove_file(source_path).await {
                        Ok(()) => Ok(()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(DomainError::InternalError(format!(
                            "Copied file {:?} -> {:?}, but failed to remove source file: {}",
                            source_path, target_path, error
                        ))),
                    }
                }
                (Some(_), Some(_)) => Err(DomainError::InternalError(format!(
                    "Failed to move file {:?} -> {:?}. Rename error: {}. Source and target both exist after failure.",
                    source_path, target_path, rename_error
                ))),
                (None, None) => Err(DomainError::InternalError(format!(
                    "Failed to move file {:?} -> {:?}. Rename error: {}. Source and target are both missing after failure.",
                    source_path, target_path, rename_error
                ))),
                (Some(_), None) => Err(DomainError::InvalidData(format!(
                    "Source path is not a file after failed move: {}",
                    source_path.display()
                ))),
                (None, Some(_)) => Err(DomainError::InvalidData(format!(
                    "Target path is not a file after failed move: {}",
                    target_path.display()
                ))),
            }
        }
    }
}

/// Atomically publish a completed temporary file on the same filesystem.
/// The caller must flush its writer first. Rename failures never fall back to
/// overwriting the target in place or guessing that the operation succeeded.
///
/// On Windows the target's name can be missing for milliseconds when the file it replaces
/// is open, so a caller whose readers race the replace must keep them apart.
pub async fn replace_file(temp_path: &Path, target_path: &Path) -> Result<(), DomainError> {
    tokio_fs::rename(temp_path, target_path)
        .await
        .map_err(|error| {
            DomainError::file_io(
                "replace",
                format!("{} from {}", target_path.display(), temp_path.display()),
                error,
            )
        })
}

/// Blocking variant for startup and blocking file writers.
pub fn replace_file_blocking(temp_path: &Path, target_path: &Path) -> Result<(), DomainError> {
    std::fs::rename(temp_path, target_path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to replace {} with {}: {error}",
            target_path.display(),
            temp_path.display()
        ))
    })
}

/// Outcome of publishing a file to a target path without overwriting an existing entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoOverwritePublishOutcome {
    /// The target path was created with the source file's contents.
    Published,
    /// An entry already existed at the target path and was left untouched.
    AlreadyExists,
}

/// Publish `source_path` to `target_path` without overwriting an existing entry.
///
/// Tries `std::fs::hard_link` first for zero-copy atomic creation. When the
/// filesystem disallows hard links on an absent target (for example Android
/// external storage FUSE/sdcardfs returning `EACCES`, FAT32/exFAT returning
/// `Unsupported`, or cross-device mounts), falls back to kernel-enforced
/// `OpenOptions::create_new` copy + `sync_all`. Does not remove `source_path`.
pub fn publish_file_no_overwrite_blocking(
    source_path: &Path,
    target_path: &Path,
) -> io::Result<NoOverwritePublishOutcome> {
    publish_file_no_overwrite_with_fallback_hook_blocking(source_path, target_path, || Ok(()))
}

/// Publish `source_path` to `target_path` without overwriting an existing entry,
/// invoking `on_before_create_new` immediately before creating `target_path` ONLY
/// when falling back from `hard_link` to non-atomic `create_new` copy.
///
/// When `std::fs::hard_link` succeeds, `on_before_create_new` is never called.
/// In the fallback path, `source_path` is opened before invoking
/// `on_before_create_new` or creating `target_path`, so a missing or unreadable
/// source fails without running the hook or touching `target_path`.
pub fn publish_file_no_overwrite_with_fallback_hook_blocking<F>(
    source_path: &Path,
    target_path: &Path,
    on_before_create_new: F,
) -> io::Result<NoOverwritePublishOutcome>
where
    F: FnOnce() -> io::Result<()>,
{
    match std::fs::hard_link(source_path, target_path) {
        Ok(()) => Ok(NoOverwritePublishOutcome::Published),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(NoOverwritePublishOutcome::AlreadyExists)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::Unsupported
                    | io::ErrorKind::CrossesDevices
                    | io::ErrorKind::PermissionDenied
            ) =>
        {
            match std::fs::symlink_metadata(target_path) {
                Ok(_) => Ok(NoOverwritePublishOutcome::AlreadyExists),
                Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound => {
                    publish_file_via_create_new_blocking(
                        source_path,
                        target_path,
                        on_before_create_new,
                    )
                }
                Err(meta_err) => Err(meta_err),
            }
        }
        Err(error) => Err(error),
    }
}

fn publish_file_via_create_new_blocking<F>(
    source_path: &Path,
    target_path: &Path,
    on_before_create_new: F,
) -> io::Result<NoOverwritePublishOutcome>
where
    F: FnOnce() -> io::Result<()>,
{
    let mut src = std::fs::File::open(source_path)?;
    on_before_create_new()?;

    let mut dst = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target_path)
    {
        Ok(file) => file,
        Err(open_err)
            if open_err.kind() == io::ErrorKind::AlreadyExists
                || (open_err.kind() == io::ErrorKind::PermissionDenied
                    && std::fs::symlink_metadata(target_path).is_ok()) =>
        {
            return Ok(NoOverwritePublishOutcome::AlreadyExists);
        }
        Err(open_err) => return Err(open_err),
    };

    let copy_result = (|| -> io::Result<()> {
        io::copy(&mut src, &mut dst)?;
        dst.sync_all()
    })();

    if let Err(error) = copy_result {
        drop(dst);
        let _ = std::fs::remove_file(target_path);
        return Err(error);
    }

    Ok(NoOverwritePublishOutcome::Published)
}

/// Sync a completed temporary file before atomically publishing it.
/// Pass the original writing handle, after flushing any buffered writer. Reopening
/// the path can miss earlier writeback errors on Linux. Sync failures leave the target intact.
/// File data is synced; add platform-specific directory sync if callers
/// require crash durability of the subsequent rename as well.
pub async fn persist_file(
    file: tokio_fs::File,
    temp_path: &Path,
    target_path: &Path,
) -> Result<(), DomainError> {
    let file = file.into_std().await;
    let temp_path = temp_path.to_owned();
    let target_path = target_path.to_owned();
    tokio::task::spawn_blocking(move || persist_file_blocking(file, &temp_path, &target_path))
        .await
        .map_err(|error| DomainError::InternalError(format!("File publish task failed: {error}")))?
}

/// Blocking variant of [`persist_file`], consuming the original writing handle.
pub fn persist_file_blocking(
    file: std::fs::File,
    temp_path: &Path,
    target_path: &Path,
) -> Result<(), DomainError> {
    file.sync_all().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to sync staged file {} for {}: {error}",
            temp_path.display(),
            target_path.display()
        ))
    })?;
    drop(file);
    replace_file_blocking(temp_path, target_path)
}

/// Stream JSON into a staging file and publish by atomic replacement without forcing a disk sync.
pub fn write_json_file_blocking<T: Serialize + ?Sized>(
    path: &Path,
    data: &T,
) -> Result<(), DomainError> {
    write_staged_blocking(path, false, |writer| {
        serde_json::to_writer_pretty(writer, data).map_err(|error| {
            DomainError::InvalidData(format!("Failed to serialize {}: {error}", path.display()))
        })
    })
}

/// Stream JSON into a staging file, sync it, then publish by atomic replacement.
pub fn persist_json_file_blocking<T: Serialize + ?Sized>(
    path: &Path,
    data: &T,
) -> Result<(), DomainError> {
    write_staged_blocking(path, true, |writer| {
        serde_json::to_writer_pretty(writer, data).map_err(|error| {
            DomainError::InvalidData(format!("Failed to serialize {}: {error}", path.display()))
        })
    })
}

/// Write bytes into a staging file, sync it, then publish by atomic replacement.
pub fn persist_bytes_file_blocking(path: &Path, bytes: &[u8]) -> Result<(), DomainError> {
    write_staged_blocking(path, true, |writer| {
        io::Write::write_all(writer, bytes).map_err(|error| {
            DomainError::InternalError(format!("Failed to write {}: {error}", path.display()))
        })
    })
}

/// Write with atomic replacement, without forcing a disk sync.
pub fn write_file_blocking(
    path: &Path,
    write: impl FnOnce(&mut io::BufWriter<std::fs::File>) -> Result<(), DomainError>,
) -> Result<(), DomainError> {
    write_staged_blocking(path, false, write)
}

fn write_staged_blocking(
    path: &Path,
    sync_to_disk: bool,
    write: impl FnOnce(&mut io::BufWriter<std::fs::File>) -> Result<(), DomainError>,
) -> Result<(), DomainError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            DomainError::InternalError(format!("Failed to create {}: {error}", parent.display()))
        })?;
    }
    let temp_path = unique_temp_path(path);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|error| {
            DomainError::InternalError(format!("Failed to create {}: {error}", temp_path.display()))
        })?;
    let result = (|| {
        let mut writer = io::BufWriter::new(file);
        write(&mut writer)?;
        let file = writer.into_inner().map_err(|error| {
            DomainError::InternalError(format!("Failed to finish {}: {error}", temp_path.display()))
        })?;
        if sync_to_disk {
            persist_file_blocking(file, &temp_path, path)
        } else {
            drop(file);
            replace_file_blocking(&temp_path, path)
        }
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

fn create_directory_blocking(path: &Path) -> Result<(), DomainError> {
    if !path.exists() {
        tracing::info!("Creating directory: {:?}", path);
        std::fs::create_dir_all(path).map_err(|e| {
            tracing::error!("Failed to create directory {:?}: {}", path, e);
            DomainError::InternalError(format!("Failed to create directory: {}", e))
        })?;
    }
    Ok(())
}

/// Write JSON with atomic replacement, without forcing a disk sync.
pub async fn write_json_file<T: Serialize + ?Sized>(
    path: &Path,
    data: &T,
) -> Result<(), DomainError> {
    write_json_file_impl(path, data, false).await
}

/// Write JSON and sync the completed file before publishing it.
pub async fn persist_json_file<T: Serialize + ?Sized>(
    path: &Path,
    data: &T,
) -> Result<(), DomainError> {
    write_json_file_impl(path, data, true).await
}

async fn write_json_file_impl<T: Serialize + ?Sized>(
    path: &Path,
    data: &T,
    sync_to_disk: bool,
) -> Result<(), DomainError> {
    let json = serde_json::to_vec_pretty(data).map_err(|error| {
        DomainError::InvalidData(format!(
            "Failed to serialize JSON for {}: {error}",
            path.display()
        ))
    })?;
    write_bytes_file_impl(path, &json, sync_to_disk).await
}

/// Write bytes with atomic replacement, without forcing a disk sync.
pub async fn write_bytes_file(path: &Path, bytes: &[u8]) -> Result<(), DomainError> {
    write_bytes_file_impl(path, bytes, false).await
}

/// Write bytes and sync the completed file before publishing it.
pub async fn persist_bytes_file(path: &Path, bytes: &[u8]) -> Result<(), DomainError> {
    write_bytes_file_impl(path, bytes, true).await
}

async fn write_bytes_file_impl(
    path: &Path,
    bytes: &[u8],
    sync_to_disk: bool,
) -> Result<(), DomainError> {
    use tokio::io::AsyncWriteExt;

    if let Some(parent) = path.parent() {
        create_dir_all(parent).await.map_err(|error| {
            DomainError::InternalError(format!("Failed to create {}: {error}", parent.display()))
        })?;
    }
    let temp_path = unique_temp_path(path);
    let mut file = tokio_fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Failed to create {}: {error}", temp_path.display()))
        })?;
    let result = async {
        let written = async {
            file.write_all(bytes).await?;
            file.flush().await
        }
        .await;
        written.map_err(|error: io::Error| {
            DomainError::InternalError(format!("Failed to write {}: {error}", temp_path.display()))
        })?;
        if sync_to_disk {
            persist_file(file, &temp_path, path).await
        } else {
            drop(file);
            replace_file(&temp_path, path).await
        }
    }
    .await;
    if result.is_err() {
        let _ = tokio_fs::remove_file(&temp_path).await;
    }
    result
}

/// How many files a directory scan reads at once.
pub fn scan_parallelism() -> usize {
    static PARALLELISM: LazyLock<usize> = LazyLock::new(|| {
        std::thread::available_parallelism()
            .map_or(4, NonZeroUsize::get)
            .min(8)
    });
    *PARALLELISM
}

/// Blocking variant that lists regular files with `extension` in `dir`.
pub fn list_files_with_extension_blocking(
    dir: &Path,
    extension: &str,
) -> Result<Vec<PathBuf>, DomainError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            tracing::error!("Failed to read directory {:?}: {}", dir, error);
            return Err(DomainError::InternalError(format!(
                "Failed to read directory: {}",
                error
            )));
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            tracing::error!("Failed to read directory entry: {}", error);
            DomainError::InternalError(format!("Failed to read directory entry: {}", error))
        })?;
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext == extension) {
            continue;
        }
        let is_file = match entry.file_type() {
            Ok(file_type) if file_type.is_file() => true,
            Ok(file_type) if file_type.is_symlink() => path.is_file(),
            Ok(_) => false,
            Err(_) => path.is_file(),
        };
        if is_file {
            files.push(path);
        }
    }

    Ok(files)
}

/// List files in a directory with a specific extension
///
/// Batches directory enumeration in a single blocking task to avoid per-entry async scheduling.
pub async fn list_files_with_extension(
    dir: &Path,
    extension: &str,
) -> Result<Vec<PathBuf>, DomainError> {
    tracing::debug!(
        "Listing files with extension '{}' in directory: {:?}",
        extension,
        dir
    );

    let dir = dir.to_path_buf();
    let extension = extension.to_owned();
    tokio::task::spawn_blocking(move || list_files_with_extension_blocking(&dir, &extension))
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Directory listing task failed: {error}"))
        })?
}

/// Delete a file
///
/// This is an async function that deletes a file from the filesystem.
/// It uses tokio's async file I/O operations for better performance and non-blocking behavior.
pub async fn delete_file(path: &Path) -> Result<(), DomainError> {
    tracing::debug!("Deleting file: {:?}", path);

    if !path.exists() {
        return Ok(());
    }

    tokio_fs::remove_file(path).await.map_err(|e| {
        tracing::error!("Failed to delete file {:?}: {}", path, e);
        DomainError::InternalError(format!("Failed to delete file: {}", e))
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::Read;

    #[tokio::test]
    async fn persist_file_keeps_existing_target_when_stage_is_missing() {
        use tokio::io::AsyncWriteExt;

        let temp = tempfile::tempdir().expect("create temp dir");
        let stage = temp.path().join("missing.txt");
        let target = temp.path().join("target.txt");
        tokio_fs::write(&target, b"old").await.unwrap();
        let mut file = tokio_fs::File::create(&stage).await.unwrap();
        file.write_all(b"new").await.unwrap();
        file.flush().await.unwrap();
        tokio_fs::remove_file(&stage).await.unwrap();

        persist_file(file, &stage, &target)
            .await
            .expect_err("missing stage must fail");
        assert_eq!(tokio_fs::read(&target).await.unwrap(), b"old");
    }

    #[test]
    fn replace_keeping_original_leaves_a_file_that_already_holds_the_bytes() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let path = temp.path().join("settings.json");
        std::fs::write(&path, b"same").unwrap();

        let kept = replace_keeping_original_blocking(&path, KeptOriginal::SafeMode, b"same");

        assert_eq!(kept.unwrap(), None);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn persist_file_can_publish_read_only_stage() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncWriteExt;

        let temp = tempfile::tempdir().expect("create temp dir");
        let stage = temp.path().join("stage.txt");
        let target = temp.path().join("target.txt");
        let mut file = tokio_fs::File::create(&stage).await.unwrap();
        file.write_all(b"new").await.unwrap();
        file.flush().await.unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o400))
            .await
            .unwrap();

        persist_file(file, &stage, &target).await.unwrap();
        assert_eq!(tokio_fs::read(&target).await.unwrap(), b"new");
        assert!(!stage.exists());
    }

    #[tokio::test]
    async fn move_file_no_replace_with_fallback_moves_file() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();

        let source = root.join("source.txt");
        let target = root.join("nested").join("target.txt");
        tokio_fs::write(&source, b"payload")
            .await
            .expect("write source file");

        move_file_no_replace_with_fallback(&source, &target)
            .await
            .expect("move file");

        let bytes = tokio_fs::read(&target).await.expect("read target");
        assert_eq!(&bytes, b"payload");
        assert!(!source.exists(), "source file should be moved/removed");
    }

    #[tokio::test]
    async fn move_file_no_replace_with_fallback_rejects_existing_target() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();

        let source = root.join("source.txt");
        let target = root.join("target.txt");
        tokio_fs::write(&source, b"source")
            .await
            .expect("write source file");
        tokio_fs::write(&target, b"target")
            .await
            .expect("write target file");

        let error = move_file_no_replace_with_fallback(&source, &target)
            .await
            .expect_err("existing target should fail");

        assert!(
            matches!(error, DomainError::InvalidData(message) if message.contains("Target file already exists"))
        );
        assert_eq!(
            tokio_fs::read(&source).await.expect("read source"),
            b"source"
        );
        assert_eq!(
            tokio_fs::read(&target).await.expect("read target"),
            b"target"
        );
    }

    #[tokio::test]
    async fn copy_file_no_replace_keeps_existing_target() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();

        let source = root.join("source.txt");
        let target = root.join("target.txt");
        tokio_fs::write(&source, b"source")
            .await
            .expect("write source file");
        tokio_fs::write(&target, b"target")
            .await
            .expect("write target file");

        let error = copy_file_no_replace(&source, &target)
            .await
            .expect_err("existing target should fail");

        assert!(!error.target_created);
        assert_eq!(
            tokio_fs::read(&source).await.expect("read source"),
            b"source"
        );
        assert_eq!(
            tokio_fs::read(&target).await.expect("read target"),
            b"target"
        );
    }

    #[tokio::test]
    async fn write_json_file_replaces_target_entry_so_open_handles_keep_old_bytes() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();

        let path = root.join("settings.json");
        persist_json_file(&path, &json!({ "version": 1u32, "payload": "old" }))
            .await
            .expect("write initial json");

        // Keep the original file handle open across the rewrite. If the write is implemented
        // as temp+rename replacement, the open handle continues to point at the old inode.
        let mut old_handle = std::fs::File::open(&path).expect("open old handle");

        persist_json_file(&path, &json!({ "version": 2u32, "payload": "new" }))
            .await
            .expect("write updated json");

        let mut old_contents = String::new();
        old_handle
            .read_to_string(&mut old_contents)
            .expect("read from old handle");

        let on_disk_contents = tokio_fs::read_to_string(&path)
            .await
            .expect("read via path");

        let old_json: Value = serde_json::from_str(&old_contents).expect("parse old json");
        let new_json: Value = serde_json::from_str(&on_disk_contents).expect("parse new json");

        assert_eq!(old_json.get("version"), Some(&json!(1u32)));
        assert_eq!(new_json.get("version"), Some(&json!(2u32)));
    }

    #[tokio::test]
    async fn write_json_file_does_not_modify_target_on_serialization_error() {
        struct FailingSerialize;

        impl Serialize for FailingSerialize {
            fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                Err(serde::ser::Error::custom("intentional serialization error"))
            }
        }

        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();

        let path = root.join("settings.json");
        write_json_file(&path, &json!({ "ok": true }))
            .await
            .expect("write initial json");

        let before: Value = read_json_file(&path).await.expect("read initial json");

        let err = write_json_file(&path, &FailingSerialize)
            .await
            .expect_err("expected serialization failure");

        match err {
            DomainError::InvalidData(_) => {}
            other => panic!("expected InvalidData, got {:?}", other),
        }

        let after: Value = read_json_file(&path).await.expect("read json after error");
        assert_eq!(after, before);
    }

    #[test]
    fn publish_file_via_create_new_enforces_no_overwrite_and_cleans_up_on_missing_source() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();

        let source = root.join("source.bin");
        let target = root.join("target.bin");
        std::fs::write(&source, b"published-bytes").expect("write source");

        let mut hook_called = false;
        let outcome = publish_file_via_create_new_blocking(&source, &target, || {
            assert!(
                std::fs::symlink_metadata(&target).is_err(),
                "fallback hook must run BEFORE target_path is created"
            );
            hook_called = true;
            Ok(())
        })
        .expect("publish into absent target");
        assert_eq!(outcome, NoOverwritePublishOutcome::Published);
        assert!(hook_called, "fallback hook must be invoked before copy");
        assert_eq!(
            std::fs::read(&target).expect("read target"),
            b"published-bytes"
        );
        assert_eq!(
            std::fs::read(&source).expect("read source"),
            b"published-bytes"
        );

        let replacement = root.join("replacement.bin");
        std::fs::write(&replacement, b"must-not-overwrite").expect("write replacement");

        let outcome = publish_file_via_create_new_blocking(&replacement, &target, || Ok(()))
            .expect("existing target must return AlreadyExists");
        assert_eq!(outcome, NoOverwritePublishOutcome::AlreadyExists);
        assert_eq!(
            std::fs::read(&target).expect("read target"),
            b"published-bytes"
        );

        // Missing source fails BEFORE invoking hook or creating target_path.
        let missing_source = root.join("missing.bin");
        let fresh_target = root.join("fresh-target.bin");
        let mut missing_hook_called = false;
        let error = publish_file_via_create_new_blocking(&missing_source, &fresh_target, || {
            missing_hook_called = true;
            Ok(())
        })
        .expect_err("missing source must fail");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            !missing_hook_called,
            "missing source must fail before invoking fallback hook"
        );
        assert!(
            std::fs::symlink_metadata(&fresh_target).is_err(),
            "missing source must never create target_path"
        );

        // Hook error aborts cleanly BEFORE creating target_path.
        let aborted_target = root.join("aborted-target.bin");
        let hook_err = publish_file_via_create_new_blocking(&source, &aborted_target, || {
            Err(io::Error::other("injected hook failure"))
        })
        .expect_err("hook failure must abort publish");
        assert_eq!(hook_err.kind(), io::ErrorKind::Other);
        assert!(
            std::fs::symlink_metadata(&aborted_target).is_err(),
            "aborted hook must never create target_path"
        );

        // Existing directory at target returns AlreadyExists and stays intact.
        let existing_dir = root.join("existing-dir");
        std::fs::create_dir(&existing_dir).expect("create existing dir");
        std::fs::write(existing_dir.join("keep.txt"), b"keep").expect("write marker in dir");
        let dir_outcome = publish_file_via_create_new_blocking(&source, &existing_dir, || Ok(()))
            .expect("existing directory must return AlreadyExists");
        assert_eq!(dir_outcome, NoOverwritePublishOutcome::AlreadyExists);
        assert!(existing_dir.is_dir());
        assert_eq!(
            std::fs::read(existing_dir.join("keep.txt")).expect("read dir marker"),
            b"keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn publish_file_via_create_new_leaves_dangling_symlink_untouched() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let root = temp.path();

        let source = root.join("source.bin");
        std::fs::write(&source, b"source-bytes").expect("write source");

        let dangling = root.join("dangling.bin");
        let nonexistent = root.join("does-not-exist.bin");
        std::os::unix::fs::symlink(&nonexistent, &dangling).expect("create dangling symlink");

        let outcome = publish_file_via_create_new_blocking(&source, &dangling, || Ok(()))
            .expect("dangling symlink must return AlreadyExists");
        assert_eq!(outcome, NoOverwritePublishOutcome::AlreadyExists);
        assert!(
            std::fs::symlink_metadata(&dangling)
                .expect("dangling symlink metadata")
                .file_type()
                .is_symlink(),
            "dangling symlink must remain intact"
        );
        assert!(
            std::fs::symlink_metadata(&nonexistent).is_err(),
            "dangling symlink target must not be created"
        );
    }
}
