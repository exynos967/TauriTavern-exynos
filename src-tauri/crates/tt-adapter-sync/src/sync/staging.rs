use std::path::PathBuf;
use std::sync::Arc;

use tt_ports::sync::SyncStagedPayloadReader;
use uuid::Uuid;

const SYNC_PULL_STAGING_ROOT_SEGMENTS: [&str; 2] = ["_tauritavern", ".staging"];
const SYNC_PULL_STAGING_PREFIX: &str = "sync-pull-";
#[cfg(any(windows, test))]
const SYNC_PULL_PRESERVED_PREFIX: &str = "preserved-sync-pull-";
const SYNC_PULL_PRESERVE_MARKER_PREFIX: &str = ".preserve-";

/// Maximum compressed byte size accepted for a single staged SQLite-owned pull payload (257 MiB).
/// Matches LREC's `MAX_RECORD_COMPRESSED_BYTES` envelope cap while preventing hostile multi-GB
/// streams from exhausting local disk or RAM before decode.
pub(crate) const MAX_STAGED_RECORD_BYTES: u64 = 257 * 1024 * 1024;

pub(super) fn staging_dir_uuid_suffix(name: &str) -> Option<&str> {
    name.strip_prefix(SYNC_PULL_STAGING_PREFIX)
        .filter(|suffix| Uuid::parse_str(suffix).is_ok())
}

/// Strictly validates that a directory name matches our generated `sync-pull-<uuid>` format
/// so orphan cleanup never touches unrelated user/external directories sharing the prefix (P2-02)
/// or quarantined `preserved-sync-pull-<uuid>` directories (P1-03-R2).
pub(super) fn is_valid_sync_pull_staging_dir_name(name: &str) -> bool {
    staging_dir_uuid_suffix(name).is_some()
}

#[cfg(any(windows, test))]
pub(super) fn preserved_staging_dir_name(staging_dir_name: &str) -> Option<String> {
    staging_dir_uuid_suffix(staging_dir_name)
        .map(|uuid| format!("{SYNC_PULL_PRESERVED_PREFIX}{uuid}"))
}

pub(super) fn preserve_marker_file_name(staging_dir_name: &str) -> Option<String> {
    staging_dir_uuid_suffix(staging_dir_name)
        .map(|uuid| format!("{SYNC_PULL_PRESERVE_MARKER_PREFIX}{uuid}"))
}

/// Handle returned when allocating and opening a fresh staged payload file on disk.
pub(super) struct OpenedStagedFile {
    pub(super) file: std::fs::File,
    pub(super) file_name: String,
    pub(super) staged_path: PathBuf,
    pub(super) reader: Arc<dyn SyncStagedPayloadReader>,
}

#[cfg(unix)]
mod imp {
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io::{self, ErrorKind, Read as _};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use tt_domain::errors::DomainError;
    use tt_ports::sync::SyncStagedPayloadReader;
    use ttsync_core::error::SyncError;
    use uuid::Uuid;

    #[cfg(test)]
    use super::MAX_STAGED_RECORD_BYTES;
    use super::{
        OpenedStagedFile, SYNC_PULL_STAGING_PREFIX, SYNC_PULL_STAGING_ROOT_SEGMENTS,
        is_valid_sync_pull_staging_dir_name, preserve_marker_file_name,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct FileIdentity {
        dev: u64,
        ino: u64,
    }

    #[allow(clippy::unnecessary_cast)]
    fn is_dir_mode(mode: u32) -> bool {
        (mode & (libc::S_IFMT as u32)) == (libc::S_IFDIR as u32)
    }

    #[allow(clippy::unnecessary_cast)]
    fn is_reg_mode(mode: u32) -> bool {
        (mode & (libc::S_IFMT as u32)) == (libc::S_IFREG as u32)
    }

    fn to_cstring_bytes(bytes: &[u8], label: &str) -> Result<CString, SyncError> {
        CString::new(bytes).map_err(|_| {
            SyncError::InvalidData(format!("Staging path component contains NUL byte: {label}"))
        })
    }

    fn path_to_cstring(path: &Path) -> Result<CString, SyncError> {
        to_cstring_bytes(path.as_os_str().as_bytes(), &path.display().to_string())
    }

    #[allow(clippy::unnecessary_cast)]
    fn fstat_raw(fd: RawFd) -> io::Result<(FileIdentity, u32)> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `st` points to valid writable storage and `fd` is a live file descriptor.
        let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        Ok((
            FileIdentity {
                dev: st.st_dev as u64,
                ino: st.st_ino as u64,
            },
            st.st_mode as u32,
        ))
    }

    #[allow(clippy::unnecessary_cast)]
    fn fstatat_nofollow(dir_fd: RawFd, name: &CStr) -> io::Result<(FileIdentity, u32)> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `name` is NUL-terminated and `st` points to valid writable storage.
        let rc = unsafe {
            libc::fstatat(
                dir_fd,
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        Ok((
            FileIdentity {
                dev: st.st_dev as u64,
                ino: st.st_ino as u64,
            },
            st.st_mode as u32,
        ))
    }

    fn open_root_dir(sync_root: &Path) -> Result<(OwnedFd, FileIdentity), SyncError> {
        let c_root = path_to_cstring(sync_root)?;
        // SAFETY: `c_root` is NUL-terminated; flags request read-only non-blocking directory open.
        let fd = unsafe {
            libc::open(
                c_root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return Err(SyncError::Io(format!(
                "Failed to open sync root directory {}: {err}",
                sync_root.display()
            )));
        }
        // SAFETY: `fd` was just returned as a valid owned descriptor by `libc::open`.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let (identity, mode) = fstat_raw(owned.as_raw_fd()).map_err(|err| {
            SyncError::Io(format!(
                "Failed to stat sync root directory {}: {err}",
                sync_root.display()
            ))
        })?;
        if !is_dir_mode(mode) {
            return Err(SyncError::InvalidData(format!(
                "Sync root is not a directory: {}",
                sync_root.display()
            )));
        }
        Ok((owned, identity))
    }

    fn open_child_dir_nofollow(
        parent: &OwnedFd,
        name: &CStr,
        display_name: &str,
    ) -> Result<Option<(OwnedFd, FileIdentity)>, SyncError> {
        // SAFETY: `parent` is a live directory fd and `name` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY
                    | libc::O_DIRECTORY
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC
                    | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error();
            if err.kind() == ErrorKind::NotFound {
                return Ok(None);
            }
            if raw == Some(libc::ELOOP) || raw == Some(libc::ENOTDIR) || raw == Some(libc::EMLINK) {
                return Err(SyncError::InvalidData(format!(
                    "Refusing to traverse non-directory or symlink sync staging segment `{display_name}`: {err}"
                )));
            }
            return Err(SyncError::Io(format!(
                "Failed to open sync staging directory segment `{display_name}`: {err}"
            )));
        }
        // SAFETY: `fd` is a newly opened owned descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let (identity, mode) = fstat_raw(owned.as_raw_fd()).map_err(|err| {
            SyncError::Io(format!(
                "Failed to stat sync staging directory `{display_name}`: {err}"
            ))
        })?;
        if !is_dir_mode(mode) {
            return Err(SyncError::InvalidData(format!(
                "Refusing non-directory sync staging segment `{display_name}`"
            )));
        }
        Ok(Some((owned, identity)))
    }

    fn ensure_child_dir_nofollow(
        parent: &OwnedFd,
        name: &str,
    ) -> Result<(OwnedFd, FileIdentity), SyncError> {
        let c_name = to_cstring_bytes(name.as_bytes(), name)?;
        if let Some(found) = open_child_dir_nofollow(parent, &c_name, name)? {
            return Ok(found);
        }
        // SAFETY: `parent` is a live directory fd and `c_name` is a single NUL-terminated segment.
        let rc = unsafe { libc::mkdirat(parent.as_raw_fd(), c_name.as_ptr(), 0o700) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != ErrorKind::AlreadyExists {
                return Err(SyncError::Io(format!(
                    "Failed to create sync staging directory `{name}`: {err}"
                )));
            }
        }
        open_child_dir_nofollow(parent, &c_name, name)?.ok_or_else(|| {
            SyncError::Io(format!(
                "Sync staging directory `{name}` disappeared immediately after creation"
            ))
        })
    }

    fn list_dir_entries_fd(dir_fd: &OwnedFd) -> io::Result<Vec<CString>> {
        // SAFETY: Duplicate the directory fd so `closedir` closes only the duplicate.
        let dup_fd = unsafe { libc::dup(dir_fd.as_raw_fd()) };
        if dup_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `dup_fd` is a valid directory descriptor owned exclusively by `fdopendir`.
        let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
        if dir_ptr.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed so we must close `dup_fd` ourselves.
            unsafe {
                libc::close(dup_fd);
            }
            return Err(err);
        }

        struct DirGuard(*mut libc::DIR);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                // SAFETY: `self.0` is a valid non-null `DIR*` returned by `fdopendir`.
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }
        let _guard = DirGuard(dir_ptr);

        let mut names = Vec::new();
        loop {
            // SAFETY: Clear errno before calling `readdir` to distinguish EOF from errors.
            let entry_ptr = unsafe {
                set_errno_zero();
                libc::readdir(dir_ptr)
            };
            if entry_ptr.is_null() {
                let err = io::Error::last_os_error();
                if err.raw_os_error().unwrap_or(0) != 0 {
                    return Err(err);
                }
                break;
            }
            // SAFETY: `entry_ptr` is non-null and `d_name` is NUL-terminated inside the dirent.
            let c_name = unsafe { CStr::from_ptr((*entry_ptr).d_name.as_ptr()) };
            let bytes = c_name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(c_name.to_owned());
        }
        Ok(names)
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    unsafe fn set_errno_zero() {
        // SAFETY: `__error()` returns thread-local errno pointer on Apple platforms.
        unsafe {
            *libc::__error() = 0;
        }
    }

    #[cfg(target_os = "linux")]
    unsafe fn set_errno_zero() {
        // SAFETY: `__errno_location()` returns thread-local errno pointer on glibc/musl Linux.
        unsafe {
            *libc::__errno_location() = 0;
        }
    }

    #[cfg(target_os = "android")]
    unsafe fn set_errno_zero() {
        // SAFETY: `__errno()` returns thread-local errno pointer on Android Bionic.
        unsafe {
            *libc::__errno() = 0;
        }
    }

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "android"
    )))]
    unsafe fn set_errno_zero() {}

    fn unlink_at_checked(dir_fd: &OwnedFd, name: &CStr, is_dir: bool) -> io::Result<()> {
        let flags = if is_dir { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: `dir_fd` is a valid directory fd and `name` is NUL-terminated.
        let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), flags) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::NotFound {
                return Ok(());
            }
            return Err(err);
        }
        Ok(())
    }

    /// Recursively empties a verified non-symlink directory via bound directory descriptors,
    /// never following symlinks or resolving absolute paths.
    fn clear_bound_dir_contents(dir_fd: &OwnedFd, label: &str) -> Result<(), io::Error> {
        let entries = list_dir_entries_fd(dir_fd)?;
        for entry in entries {
            let entry_label = entry.to_string_lossy();
            let (_, mode) = match fstatat_nofollow(dir_fd.as_raw_fd(), &entry) {
                Ok(info) => info,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            if is_dir_mode(mode) {
                // SAFETY: Open child directory without following symlinks or blocking on FIFOs.
                let child_fd = unsafe {
                    libc::openat(
                        dir_fd.as_raw_fd(),
                        entry.as_ptr(),
                        libc::O_RDONLY
                            | libc::O_DIRECTORY
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC
                            | libc::O_NONBLOCK,
                    )
                };
                if child_fd < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == ErrorKind::NotFound {
                        continue;
                    }
                    return Err(err);
                }
                // SAFETY: `child_fd` is a newly opened owned descriptor.
                let child_owned = unsafe { OwnedFd::from_raw_fd(child_fd) };
                clear_bound_dir_contents(&child_owned, &format!("{label}/{entry_label}"))?;
                drop(child_owned);
                unlink_at_checked(dir_fd, &entry, true)?;
            } else {
                unlink_at_checked(dir_fd, &entry, false)?;
            }
        }
        Ok(())
    }

    /// Sweeps orphaned `sync-pull-<uuid>` staging directories left behind by a previously crashed
    /// pull using bound `O_DIRECTORY | O_NOFOLLOW` descriptors (P1-03 + P2-02).
    ///
    /// Caller MUST hold the exclusive database maintenance lock (`prepare(..., receiving = true)`).
    pub(crate) fn cleanup_orphan_sync_pull_staging_dirs(sync_root: &Path) -> Result<(), SyncError> {
        let (root_fd, _) = open_root_dir(sync_root)?;
        let c_tt = to_cstring_bytes(
            SYNC_PULL_STAGING_ROOT_SEGMENTS[0].as_bytes(),
            SYNC_PULL_STAGING_ROOT_SEGMENTS[0],
        )?;
        let Some((tt_fd, _)) =
            open_child_dir_nofollow(&root_fd, &c_tt, SYNC_PULL_STAGING_ROOT_SEGMENTS[0])?
        else {
            return Ok(());
        };
        let c_staging = to_cstring_bytes(
            SYNC_PULL_STAGING_ROOT_SEGMENTS[1].as_bytes(),
            SYNC_PULL_STAGING_ROOT_SEGMENTS[1],
        )?;
        let Some((staging_fd, _)) =
            open_child_dir_nofollow(&tt_fd, &c_staging, SYNC_PULL_STAGING_ROOT_SEGMENTS[1])?
        else {
            return Ok(());
        };

        let entries = list_dir_entries_fd(&staging_fd).map_err(|err| {
            SyncError::Io(format!(
                "Failed to list sync pull staging directory under {}: {err}",
                sync_root.display()
            ))
        })?;
        for entry in entries {
            let Ok(name_str) = entry.to_str() else {
                continue;
            };
            if !is_valid_sync_pull_staging_dir_name(name_str) {
                continue;
            }
            if let Some(marker_name) = preserve_marker_file_name(name_str)
                && let Ok(c_marker) = to_cstring_bytes(marker_name.as_bytes(), &marker_name)
                && fstatat_nofollow(staging_fd.as_raw_fd(), &c_marker).is_ok()
            {
                tracing::warn!(
                    orphan = name_str,
                    marker = %marker_name,
                    "Preserving quarantined sync pull staging directory marked for protection"
                );
                continue;
            }
            let (expected_id, mode) = match fstatat_nofollow(staging_fd.as_raw_fd(), &entry) {
                Ok(info) => info,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => {
                    tracing::warn!(
                        orphan = name_str,
                        error = %err,
                        "Failed to inspect orphan sync pull staging entry; will retry on next sync"
                    );
                    continue;
                }
            };
            if !is_dir_mode(mode) {
                continue;
            }
            match open_child_dir_nofollow(&staging_fd, &entry, name_str) {
                Ok(Some((orphan_fd, opened_id))) => {
                    if opened_id != expected_id {
                        tracing::warn!(
                            orphan = name_str,
                            "Skipping orphan sync pull staging directory whose identity changed concurrently"
                        );
                        continue;
                    }
                    if let Err(err) = clear_bound_dir_contents(&orphan_fd, name_str) {
                        tracing::warn!(
                            orphan = name_str,
                            error = %err,
                            "Failed to clear orphan sync pull staging contents; will retry on next sync"
                        );
                        continue;
                    }
                    drop(orphan_fd);
                    if let Err(err) = unlink_at_checked(&staging_fd, &entry, true) {
                        tracing::warn!(
                            orphan = name_str,
                            error = %err,
                            "Failed to remove orphan sync pull staging directory; will retry on next sync"
                        );
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        orphan = name_str,
                        error = %err,
                        "Failed to open orphan sync pull staging directory safely; will retry on next sync"
                    );
                }
            }
        }
        drop(staging_fd);
        if let Err(err) = unlink_at_checked(&tt_fd, &c_staging, true)
            && err.kind() != ErrorKind::DirectoryNotEmpty
            && err.raw_os_error() != Some(libc::ENOTEMPTY)
            && err.raw_os_error() != Some(libc::EEXIST)
        {
            tracing::warn!(
                error = %err,
                "Failed to prune empty sync pull staging root directory"
            );
        }
        Ok(())
    }

    struct BoundDirHandles {
        tauritavern_fd: OwnedFd,
        tauritavern_id: FileIdentity,
        staging_parent_fd: OwnedFd,
        staging_parent_id: FileIdentity,
        pull_dir_fd: OwnedFd,
        pull_dir_id: FileIdentity,
        staged_files: Vec<String>,
    }

    #[derive(Default)]
    struct StagingLifecycle {
        bound: Option<BoundDirHandles>,
        closed: bool,
    }

    /// Capability-bound disk staging workspace for incoming SQLite-owned pull payloads (Phase E1-B).
    ///
    /// All file creation, reads, and cleanup operate through bound `O_DIRECTORY | O_NOFOLLOW`
    /// directory file descriptors verified against the live ancestor chain from `sync_root`,
    /// eliminating ancestor-replacement TOCTOU windows.
    pub(crate) struct StagedPullWorkspace {
        sync_root: PathBuf,
        staging_dir_name: String,
        staging_dir: PathBuf,
        max_staged_bytes: u64,
        lifecycle: Mutex<StagingLifecycle>,
        next_seq: AtomicU64,
    }

    #[derive(Debug)]
    struct BoundStagedPayloadReader {
        workspace: Arc<StagedPullWorkspace>,
        file_name: String,
        expected_identity: FileIdentity,
    }

    impl std::fmt::Debug for StagedPullWorkspace {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("StagedPullWorkspace")
                .field("staging_dir", &self.staging_dir)
                .finish()
        }
    }

    impl SyncStagedPayloadReader for BoundStagedPayloadReader {
        fn read_bytes(&self) -> Result<Vec<u8>, DomainError> {
            self.workspace
                .read_bound_staged_file_blocking(&self.file_name, self.expected_identity)
        }
    }

    impl StagedPullWorkspace {
        #[cfg(test)]
        pub(crate) fn new(sync_root: PathBuf) -> Self {
            Self::new_with_max_bytes(sync_root, MAX_STAGED_RECORD_BYTES)
        }

        pub(crate) fn new_with_max_bytes(sync_root: PathBuf, max_staged_bytes: u64) -> Self {
            let staging_dir_name = format!("{SYNC_PULL_STAGING_PREFIX}{}", Uuid::new_v4());
            let staging_dir = sync_root
                .join(SYNC_PULL_STAGING_ROOT_SEGMENTS[0])
                .join(SYNC_PULL_STAGING_ROOT_SEGMENTS[1])
                .join(&staging_dir_name);
            Self {
                sync_root,
                staging_dir_name,
                staging_dir,
                max_staged_bytes,
                lifecycle: Mutex::new(StagingLifecycle::default()),
                next_seq: AtomicU64::new(1),
            }
        }

        /// Re-walks `sync_root -> _tauritavern -> .staging -> <pull_dir>` with `O_DIRECTORY | O_NOFOLLOW`
        /// and asserts every segment still resolves to the exact `(dev, ino)` bound at creation.
        fn verify_live_ancestors_match(&self, bound: &BoundDirHandles) -> Result<(), SyncError> {
            let (root_fd, _) = open_root_dir(&self.sync_root)?;
            let c_tt = to_cstring_bytes(
                SYNC_PULL_STAGING_ROOT_SEGMENTS[0].as_bytes(),
                SYNC_PULL_STAGING_ROOT_SEGMENTS[0],
            )?;
            let (tt_fd, tt_id) =
                open_child_dir_nofollow(&root_fd, &c_tt, SYNC_PULL_STAGING_ROOT_SEGMENTS[0])?
                    .ok_or_else(|| {
                        SyncError::InvalidData(
                            "Sync staging ancestor `_tauritavern` disappeared or was replaced"
                                .to_string(),
                        )
                    })?;
            if tt_id != bound.tauritavern_id {
                return Err(SyncError::InvalidData(
                    "Sync staging ancestor `_tauritavern` was replaced concurrently".to_string(),
                ));
            }
            let c_staging = to_cstring_bytes(
                SYNC_PULL_STAGING_ROOT_SEGMENTS[1].as_bytes(),
                SYNC_PULL_STAGING_ROOT_SEGMENTS[1],
            )?;
            let (staging_fd, staging_id) =
                open_child_dir_nofollow(&tt_fd, &c_staging, SYNC_PULL_STAGING_ROOT_SEGMENTS[1])?
                    .ok_or_else(|| {
                        SyncError::InvalidData(
                            "Sync staging ancestor `.staging` disappeared or was replaced"
                                .to_string(),
                        )
                    })?;
            if staging_id != bound.staging_parent_id {
                return Err(SyncError::InvalidData(
                    "Sync staging ancestor `.staging` was replaced concurrently".to_string(),
                ));
            }
            let c_pull =
                to_cstring_bytes(self.staging_dir_name.as_bytes(), &self.staging_dir_name)?;
            let (_, pull_id) =
                open_child_dir_nofollow(&staging_fd, &c_pull, &self.staging_dir_name)?.ok_or_else(
                    || {
                        SyncError::InvalidData(format!(
                            "Sync pull staging directory `{}` disappeared or was replaced",
                            self.staging_dir_name
                        ))
                    },
                )?;
            if pull_id != bound.pull_dir_id {
                return Err(SyncError::InvalidData(format!(
                    "Sync pull staging directory `{}` was replaced concurrently",
                    self.staging_dir_name
                )));
            }
            // Confirm our held `pull_dir_fd` itself still matches the bound identity.
            let (held_id, held_mode) = fstat_raw(bound.pull_dir_fd.as_raw_fd()).map_err(|err| {
                SyncError::Io(format!("Failed to verify bound staging dir handle: {err}"))
            })?;
            if held_id != bound.pull_dir_id || !is_dir_mode(held_mode) {
                return Err(SyncError::InvalidData(
                    "Bound sync pull staging directory handle identity mismatch".to_string(),
                ));
            }
            Ok(())
        }

        fn ensure_bound_locked<'a>(
            &self,
            guard: &'a mut StagingLifecycle,
        ) -> Result<&'a mut BoundDirHandles, SyncError> {
            if guard.closed {
                return Err(SyncError::InvalidData(
                    "Refusing to stage payload into a closed sync pull workspace".to_string(),
                ));
            }
            if let Some(ref bound) = guard.bound {
                // Never skip verification after initial creation (P1-03): reject any concurrent
                // ancestor directory replacement before opening further staged files.
                self.verify_live_ancestors_match(bound)?;
                return Ok(guard.bound.as_mut().expect("bound handles present"));
            }

            let (root_fd, _) = open_root_dir(&self.sync_root)?;
            let (tauritavern_fd, tauritavern_id) =
                ensure_child_dir_nofollow(&root_fd, SYNC_PULL_STAGING_ROOT_SEGMENTS[0])?;
            let (staging_parent_fd, staging_parent_id) =
                ensure_child_dir_nofollow(&tauritavern_fd, SYNC_PULL_STAGING_ROOT_SEGMENTS[1])?;
            let (pull_dir_fd, pull_dir_id) =
                ensure_child_dir_nofollow(&staging_parent_fd, &self.staging_dir_name)?;

            guard.bound = Some(BoundDirHandles {
                tauritavern_fd,
                tauritavern_id,
                staging_parent_fd,
                staging_parent_id,
                pull_dir_fd,
                pull_dir_id,
                staged_files: Vec::new(),
            });
            Ok(guard.bound.as_mut().expect("bound handles initialized"))
        }

        /// Atomically creates and opens a new staged `.bin` file directly under the bound
        /// `pull_dir_fd` using `openat(..., O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC)`.
        pub(crate) fn open_new_staged_file_blocking(
            self: &Arc<Self>,
        ) -> Result<OpenedStagedFile, SyncError> {
            let mut guard = self.lifecycle.lock().map_err(|_| {
                SyncError::Internal("Sync pull staging lifecycle lock poisoned".into())
            })?;
            let bound = self.ensure_bound_locked(&mut guard)?;
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let file_name = format!("{seq:08}.bin");
            let c_file = to_cstring_bytes(file_name.as_bytes(), &file_name)?;

            // SAFETY: `pull_dir_fd` is a bound `O_DIRECTORY | O_NOFOLLOW` descriptor and `c_file`
            // is a single NUL-terminated filename with no path separators.
            let raw_fd = unsafe {
                libc::openat(
                    bound.pull_dir_fd.as_raw_fd(),
                    c_file.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if raw_fd < 0 {
                let err = io::Error::last_os_error();
                return Err(SyncError::Io(format!(
                    "Failed to create bound staged sync payload `{file_name}`: {err}"
                )));
            }
            // SAFETY: `raw_fd` is a newly created exclusive descriptor owned by `File`.
            let file = unsafe { File::from_raw_fd(raw_fd) };
            let (file_id, file_mode) = fstat_raw(file.as_raw_fd()).map_err(|err| {
                SyncError::Io(format!(
                    "Failed to inspect created staged sync payload `{file_name}`: {err}"
                ))
            })?;
            if !is_reg_mode(file_mode) {
                let _ = unlink_at_checked(&bound.pull_dir_fd, &c_file, false);
                return Err(SyncError::InvalidData(format!(
                    "Created staged sync payload `{file_name}` is not a regular file"
                )));
            }
            bound.staged_files.push(file_name.clone());
            let staged_path = self.staging_dir.join(&file_name);
            let reader: Arc<dyn SyncStagedPayloadReader> = Arc::new(BoundStagedPayloadReader {
                workspace: Arc::clone(self),
                file_name: file_name.clone(),
                expected_identity: file_id,
            });
            Ok(OpenedStagedFile {
                file,
                file_name,
                staged_path,
                reader,
            })
        }

        /// Unlinks one partially written staged file directly via the bound `pull_dir_fd`.
        pub(crate) fn unlink_staged_file_blocking(&self, file_name: &str) {
            let Ok(guard) = self.lifecycle.lock() else {
                return;
            };
            let Some(ref bound) = guard.bound else {
                return;
            };
            if let Ok(c_file) = to_cstring_bytes(file_name.as_bytes(), file_name)
                && let Err(err) = unlink_at_checked(&bound.pull_dir_fd, &c_file, false)
            {
                tracing::warn!(
                    file = file_name,
                    error = %err,
                    "Failed to unlink partial staged sync payload file"
                );
            }
        }

        fn read_bound_staged_file_blocking(
            &self,
            file_name: &str,
            expected_identity: FileIdentity,
        ) -> Result<Vec<u8>, DomainError> {
            let file = {
                let guard = self.lifecycle.lock().map_err(|_| {
                    DomainError::InternalError("Sync pull staging lifecycle lock poisoned".into())
                })?;
                if guard.closed {
                    return Err(DomainError::InvalidData(
                        "Cannot read staged sync payload after staging workspace closed".into(),
                    ));
                }
                let Some(ref bound) = guard.bound else {
                    return Err(DomainError::InvalidData(
                        "Staged sync workspace has no bound directory handle".into(),
                    ));
                };
                self.verify_live_ancestors_match(bound)
                    .map_err(|err| DomainError::InvalidData(err.to_string()))?;

                let c_file = to_cstring_bytes(file_name.as_bytes(), file_name)
                    .map_err(|err| DomainError::InvalidData(err.to_string()))?;
                // SAFETY: `pull_dir_fd` is our verified bound directory fd; `c_file` is a single
                // filename; `O_NOFOLLOW` blocks symlink traversal and `O_NONBLOCK` ensures opening
                // a swapped FIFO fails immediately at the `fstat` regular-file check instead of
                // blocking indefinitely while holding SQLite/maintenance locks (P1-04).
                let raw_fd = unsafe {
                    libc::openat(
                        bound.pull_dir_fd.as_raw_fd(),
                        c_file.as_ptr(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                    )
                };
                if raw_fd < 0 {
                    let err = io::Error::last_os_error();
                    let raw = err.raw_os_error();
                    if raw == Some(libc::ELOOP) || raw == Some(libc::EMLINK) {
                        return Err(DomainError::InvalidData(format!(
                            "Refusing to read symlink staged sync payload `{file_name}`: {err}"
                        )));
                    }
                    return Err(DomainError::InternalError(format!(
                        "Failed to open bound staged sync payload `{file_name}`: {err}"
                    )));
                }
                // SAFETY: `raw_fd` is a newly opened owned descriptor.
                let file = unsafe { File::from_raw_fd(raw_fd) };
                let (actual_id, mode) = fstat_raw(file.as_raw_fd()).map_err(|err| {
                    DomainError::InternalError(format!(
                        "Failed to stat opened staged sync payload `{file_name}`: {err}"
                    ))
                })?;
                if !is_reg_mode(mode) {
                    return Err(DomainError::InvalidData(format!(
                        "Refusing non-regular staged sync payload `{file_name}`"
                    )));
                }
                if actual_id != expected_identity {
                    return Err(DomainError::InvalidData(format!(
                        "Staged sync payload `{file_name}` was replaced before commit"
                    )));
                }
                file
            };

            let file_len = file
                .metadata()
                .map_err(|err| {
                    DomainError::InternalError(format!(
                        "Failed to inspect size of bound staged sync payload `{file_name}`: {err}"
                    ))
                })?
                .len();
            if file_len > self.max_staged_bytes {
                return Err(DomainError::InvalidData(format!(
                    "Staged sync payload `{file_name}` exceeds maximum allowed size ({file_len} > {} bytes)",
                    self.max_staged_bytes
                )));
            }

            let mut bytes = Vec::new();
            file.take(self.max_staged_bytes.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|err| {
                    DomainError::InternalError(format!(
                        "Failed to read bound staged sync payload `{file_name}`: {err}"
                    ))
                })?;
            if bytes.len() as u64 > self.max_staged_bytes {
                return Err(DomainError::InvalidData(format!(
                    "Staged sync payload `{file_name}` exceeds maximum allowed size ({} bytes)",
                    self.max_staged_bytes
                )));
            }
            Ok(bytes)
        }

        /// Unconditionally cleans up staged files and the bound pull directory using ONLY the
        /// directory file descriptors captured at creation, verifying directory identity before
        /// removing the directory entry so replaced ancestors/directories are never deleted.
        pub(crate) fn cleanup(&self) {
            let bound = match self.lifecycle.lock() {
                Ok(mut guard) => {
                    guard.closed = true;
                    guard.bound.take()
                }
                Err(_) => return,
            };
            let Some(bound) = bound else {
                return;
            };

            // 1. Unlink all tracked staged files through our bound `pull_dir_fd`.
            for file_name in &bound.staged_files {
                if let Ok(c_file) = to_cstring_bytes(file_name.as_bytes(), file_name)
                    && let Err(err) = unlink_at_checked(&bound.pull_dir_fd, &c_file, false)
                {
                    tracing::warn!(
                        dir = %self.staging_dir_name,
                        file = %file_name,
                        error = %err,
                        "Failed to unlink staged sync file during cleanup"
                    );
                }
            }
            // Also sweep any residual entries inside our bound `pull_dir_fd` itself.
            if let Err(err) = clear_bound_dir_contents(&bound.pull_dir_fd, &self.staging_dir_name) {
                tracing::warn!(
                    dir = %self.staging_dir_name,
                    error = %err,
                    "Failed to sweep bound sync pull staging directory contents during cleanup"
                );
            }
            let expected_pull_id = bound.pull_dir_id;
            drop(bound.pull_dir_fd);

            // 2. Remove `self.staging_dir_name` via `staging_parent_fd` ONLY if its entry still
            // resolves (without following symlinks) to the exact `(dev, ino)` we created.
            if let Ok(c_pull) =
                to_cstring_bytes(self.staging_dir_name.as_bytes(), &self.staging_dir_name)
            {
                match fstatat_nofollow(bound.staging_parent_fd.as_raw_fd(), &c_pull) {
                    Ok((entry_id, mode)) if entry_id == expected_pull_id && is_dir_mode(mode) => {
                        if let Err(err) = unlink_at_checked(&bound.staging_parent_fd, &c_pull, true)
                        {
                            tracing::warn!(
                                dir = %self.staging_dir_name,
                                error = %err,
                                "Failed to remove bound sync pull staging directory; will retry on next sync"
                            );
                        }
                    }
                    Ok(_) => {
                        tracing::warn!(
                            dir = %self.staging_dir_name,
                            "Refusing to remove sync pull staging directory whose identity changed concurrently"
                        );
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => {
                        tracing::warn!(
                            dir = %self.staging_dir_name,
                            error = %err,
                            "Failed to verify sync pull staging directory before removal"
                        );
                    }
                }
            }

            // 3. Best-effort prune empty `.staging` through `tauritavern_fd` if its identity matches.
            let expected_staging_id = bound.staging_parent_id;
            drop(bound.staging_parent_fd);
            if let Ok(c_staging) = to_cstring_bytes(
                SYNC_PULL_STAGING_ROOT_SEGMENTS[1].as_bytes(),
                SYNC_PULL_STAGING_ROOT_SEGMENTS[1],
            ) && let Ok((entry_id, mode)) =
                fstatat_nofollow(bound.tauritavern_fd.as_raw_fd(), &c_staging)
                && entry_id == expected_staging_id
                && is_dir_mode(mode)
                && let Err(err) = unlink_at_checked(&bound.tauritavern_fd, &c_staging, true)
                && err.kind() != ErrorKind::DirectoryNotEmpty
                && err.raw_os_error() != Some(libc::ENOTEMPTY)
                && err.raw_os_error() != Some(libc::EEXIST)
            {
                tracing::warn!(
                    error = %err,
                    "Failed to prune empty `.staging` directory after pull cleanup"
                );
            }
        }
    }

    impl Drop for StagedPullWorkspace {
        fn drop(&mut self) {
            self.cleanup();
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io::{self, ErrorKind, Read as _};
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use tt_domain::errors::DomainError;
    use tt_ports::sync::SyncStagedPayloadReader;
    use ttsync_core::error::SyncError;
    use uuid::Uuid;

    #[cfg(test)]
    use super::MAX_STAGED_RECORD_BYTES;
    use super::{
        OpenedStagedFile, SYNC_PULL_STAGING_PREFIX, SYNC_PULL_STAGING_ROOT_SEGMENTS,
        is_valid_sync_pull_staging_dir_name, preserve_marker_file_name, preserved_staging_dir_name,
    };

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;

    #[repr(C)]
    struct FileTime {
        low_date_time: u32,
        high_date_time: u32,
    }

    #[repr(C)]
    struct ByHandleFileInformation {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        dw_volume_serial_number: u32,
        n_file_size_high: u32,
        n_file_size_low: u32,
        n_number_of_links: u32,
        n_file_index_high: u32,
        n_file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct WinFileIdentity {
        volume_serial: u32,
        file_index: u64,
    }

    fn handle_file_info(file: &File) -> io::Result<(WinFileIdentity, u32)> {
        let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::uninit();
        // SAFETY: `file.as_raw_handle()` is a live Win32 HANDLE and `info` points to writable
        // storage matching Win32 `BY_HANDLE_FILE_INFORMATION`.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `GetFileInformationByHandle` returned non-zero and initialized `info`.
        let info = unsafe { info.assume_init() };
        let file_index = ((info.n_file_index_high as u64) << 32) | (info.n_file_index_low as u64);
        Ok((
            WinFileIdentity {
                volume_serial: info.dw_volume_serial_number,
                file_index,
            },
            info.dw_file_attributes,
        ))
    }

    fn open_dir_no_reparse(
        path: &Path,
        allow_delete_share: bool,
    ) -> Result<Option<(File, WinFileIdentity)>, SyncError> {
        let share = if allow_delete_share {
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        } else {
            // Omitting `FILE_SHARE_DELETE` prevents concurrent rename/deletion of the active
            // staging directory by external processes while this handle is held (P1-03-R).
            FILE_SHARE_READ | FILE_SHARE_WRITE
        };
        let file = match OpenOptions::new()
            .read(true)
            .share_mode(share)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(SyncError::Io(format!(
                    "Failed to open sync staging directory {}: {err}",
                    path.display()
                )));
            }
        };
        let (identity, attrs) = handle_file_info(&file).map_err(|err| {
            SyncError::Io(format!(
                "Failed to query Win32 file identity for {}: {err}",
                path.display()
            ))
        })?;
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(SyncError::InvalidData(format!(
                "Refusing reparse-point sync staging directory: {}",
                path.display()
            )));
        }
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(SyncError::InvalidData(format!(
                "Refusing non-directory sync staging path: {}",
                path.display()
            )));
        }
        Ok(Some((file, identity)))
    }

    fn ensure_child_dir_no_reparse(
        parent: &Path,
        segment: &str,
        allow_delete_share: bool,
    ) -> Result<(PathBuf, File, WinFileIdentity), SyncError> {
        let child = parent.join(segment);
        if let Some((handle, id)) = open_dir_no_reparse(&child, allow_delete_share)? {
            return Ok((child, handle, id));
        }
        if let Err(err) = std::fs::create_dir(&child)
            && err.kind() != ErrorKind::AlreadyExists
        {
            return Err(SyncError::Io(format!(
                "Failed to create sync staging directory {}: {err}",
                child.display()
            )));
        }
        let (handle, id) = open_dir_no_reparse(&child, allow_delete_share)?.ok_or_else(|| {
            SyncError::Io(format!(
                "Sync staging directory disappeared after creation: {}",
                child.display()
            ))
        })?;
        Ok((child, handle, id))
    }

    fn remove_verified_dir_tree_no_reparse(
        dir_path: &Path,
        expected_dir_id: WinFileIdentity,
        label: &str,
    ) -> Result<(), io::Error> {
        let Some((_dir_guard, current_id)) =
            open_dir_no_reparse(dir_path, true).map_err(|err| io::Error::other(err.to_string()))?
        else {
            return Ok(());
        };
        if current_id != expected_dir_id {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("sync staging directory `{label}` identity changed concurrently"),
            ));
        }
        let entries = match std::fs::read_dir(dir_path) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = entry?;
            let child_path = entry.path();
            let child_file = match OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&child_path)
            {
                Ok(f) => f,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let (child_id, attrs) = handle_file_info(&child_file)?;
            drop(child_file);
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                // Never recurse through a reparse point; remove only the link itself.
                if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    std::fs::remove_dir(&child_path)?;
                } else {
                    std::fs::remove_file(&child_path)?;
                }
            } else if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                remove_verified_dir_tree_no_reparse(&child_path, child_id, label)?;
            } else {
                std::fs::remove_file(&child_path)?;
            }
        }
        drop(_dir_guard);
        match std::fs::remove_dir(dir_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Sweeps orphaned `sync-pull-<uuid>` staging directories on Windows while rejecting
    /// reparse points and preserving non-UUID sibling directories (P1-03-R + P2-02).
    pub(crate) fn cleanup_orphan_sync_pull_staging_dirs(sync_root: &Path) -> Result<(), SyncError> {
        let tt_dir = sync_root.join(SYNC_PULL_STAGING_ROOT_SEGMENTS[0]);
        let Some((_tt_handle, _)) = open_dir_no_reparse(&tt_dir, true)? else {
            return Ok(());
        };
        let staging_parent = tt_dir.join(SYNC_PULL_STAGING_ROOT_SEGMENTS[1]);
        let Some((_staging_handle, _)) = open_dir_no_reparse(&staging_parent, true)? else {
            return Ok(());
        };
        let entries = match std::fs::read_dir(&staging_parent) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(SyncError::Io(format!(
                    "Failed to read sync pull staging directory {}: {error}",
                    staging_parent.display()
                )));
            }
        };
        for entry in entries {
            let entry = entry.map_err(|error| {
                SyncError::Io(format!(
                    "Failed to iterate sync pull staging directory {}: {error}",
                    staging_parent.display()
                ))
            })?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !is_valid_sync_pull_staging_dir_name(name_str) {
                continue;
            }
            if let Some(marker_name) = preserve_marker_file_name(name_str)
                && std::fs::symlink_metadata(staging_parent.join(&marker_name)).is_ok()
            {
                tracing::warn!(
                    orphan = name_str,
                    marker = %marker_name,
                    "Preserving quarantined sync pull staging directory marked for protection"
                );
                continue;
            }
            let path = entry.path();
            match open_dir_no_reparse(&path, true) {
                Ok(Some((handle, dir_id))) => {
                    drop(handle);
                    if let Err(err) = remove_verified_dir_tree_no_reparse(&path, dir_id, name_str) {
                        tracing::warn!(
                            orphan = name_str,
                            error = %err,
                            "Failed to remove orphan sync pull staging directory; will retry on next sync"
                        );
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        orphan = name_str,
                        error = %err,
                        "Skipping unsafe orphan sync pull staging entry; will retry on next sync"
                    );
                }
            }
        }
        drop(_staging_handle);
        if let Err(err) = std::fs::remove_dir(&staging_parent)
            && err.kind() != ErrorKind::NotFound
            && err.kind() != ErrorKind::DirectoryNotEmpty
        {
            tracing::warn!(
                error = %err,
                "Failed to prune empty sync pull staging root directory"
            );
        }
        Ok(())
    }

    struct BoundWinHandles {
        tauritavern_dir: PathBuf,
        tauritavern_id: WinFileIdentity,
        staging_parent_dir: PathBuf,
        staging_parent_id: WinFileIdentity,
        pull_dir_id: WinFileIdentity,
        /// Active non-delete-sharing handle preventing external rename/delete of `staging_dir`
        /// while staged files are being written and committed (P1-03-R).
        pull_dir_guard: Option<File>,
        tracked_files: HashMap<String, WinFileIdentity>,
    }

    #[derive(Default)]
    struct StagingLifecycle {
        bound: Option<BoundWinHandles>,
        closed: bool,
    }

    #[derive(Debug)]
    struct BoundWinPayloadReader {
        workspace: Arc<StagedPullWorkspace>,
        file_name: String,
        expected_identity: WinFileIdentity,
    }

    impl SyncStagedPayloadReader for BoundWinPayloadReader {
        fn read_bytes(&self) -> Result<Vec<u8>, DomainError> {
            self.workspace
                .read_bound_staged_file_blocking(&self.file_name, self.expected_identity)
        }
    }

    pub(crate) struct StagedPullWorkspace {
        sync_root: PathBuf,
        staging_dir_name: String,
        staging_dir: PathBuf,
        max_staged_bytes: u64,
        lifecycle: Mutex<StagingLifecycle>,
        next_seq: AtomicU64,
    }

    impl std::fmt::Debug for StagedPullWorkspace {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("StagedPullWorkspace")
                .field("staging_dir", &self.staging_dir)
                .finish()
        }
    }

    impl StagedPullWorkspace {
        #[cfg(test)]
        pub(crate) fn new(sync_root: PathBuf) -> Self {
            Self::new_with_max_bytes(sync_root, MAX_STAGED_RECORD_BYTES)
        }

        pub(crate) fn new_with_max_bytes(sync_root: PathBuf, max_staged_bytes: u64) -> Self {
            let staging_dir_name = format!("{SYNC_PULL_STAGING_PREFIX}{}", Uuid::new_v4());
            let staging_dir = sync_root
                .join(SYNC_PULL_STAGING_ROOT_SEGMENTS[0])
                .join(SYNC_PULL_STAGING_ROOT_SEGMENTS[1])
                .join(&staging_dir_name);
            Self {
                sync_root,
                staging_dir_name,
                staging_dir,
                max_staged_bytes,
                lifecycle: Mutex::new(StagingLifecycle::default()),
                next_seq: AtomicU64::new(1),
            }
        }

        fn verify_live_ancestors_match(&self, bound: &BoundWinHandles) -> Result<(), SyncError> {
            let (_, tt_id) =
                open_dir_no_reparse(&bound.tauritavern_dir, true)?.ok_or_else(|| {
                    SyncError::InvalidData(
                        "Sync staging ancestor `_tauritavern` disappeared or was replaced"
                            .to_string(),
                    )
                })?;
            if tt_id != bound.tauritavern_id {
                return Err(SyncError::InvalidData(
                    "Sync staging ancestor `_tauritavern` was replaced concurrently".to_string(),
                ));
            }
            let (_, staging_id) = open_dir_no_reparse(&bound.staging_parent_dir, true)?
                .ok_or_else(|| {
                    SyncError::InvalidData(
                        "Sync staging ancestor `.staging` disappeared or was replaced".to_string(),
                    )
                })?;
            if staging_id != bound.staging_parent_id {
                return Err(SyncError::InvalidData(
                    "Sync staging ancestor `.staging` was replaced concurrently".to_string(),
                ));
            }
            let (_, pull_id) = open_dir_no_reparse(&self.staging_dir, true)?.ok_or_else(|| {
                SyncError::InvalidData(format!(
                    "Sync pull staging directory `{}` disappeared or was replaced",
                    self.staging_dir_name
                ))
            })?;
            if pull_id != bound.pull_dir_id {
                return Err(SyncError::InvalidData(format!(
                    "Sync pull staging directory `{}` was replaced concurrently",
                    self.staging_dir_name
                )));
            }
            if let Some(ref held) = bound.pull_dir_guard {
                let (held_id, attrs) = handle_file_info(held).map_err(|err| {
                    SyncError::Io(format!("Failed to verify bound staging dir handle: {err}"))
                })?;
                if held_id != bound.pull_dir_id
                    || (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                    || (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
                {
                    return Err(SyncError::InvalidData(
                        "Bound sync pull staging directory handle identity mismatch".to_string(),
                    ));
                }
            }
            Ok(())
        }

        fn ensure_bound_locked<'a>(
            &self,
            guard: &'a mut StagingLifecycle,
        ) -> Result<&'a mut BoundWinHandles, SyncError> {
            if guard.closed {
                return Err(SyncError::InvalidData(
                    "Refusing to stage payload into a closed sync pull workspace".to_string(),
                ));
            }
            if let Some(ref bound) = guard.bound {
                self.verify_live_ancestors_match(bound)?;
                return Ok(guard.bound.as_mut().expect("bound handles present"));
            }

            let (tauritavern_dir, _tt_handle, tauritavern_id) = ensure_child_dir_no_reparse(
                &self.sync_root,
                SYNC_PULL_STAGING_ROOT_SEGMENTS[0],
                true,
            )?;
            let (staging_parent_dir, _staging_handle, staging_parent_id) =
                ensure_child_dir_no_reparse(
                    &tauritavern_dir,
                    SYNC_PULL_STAGING_ROOT_SEGMENTS[1],
                    true,
                )?;
            let (_pull_path, pull_dir_guard, pull_dir_id) =
                ensure_child_dir_no_reparse(&staging_parent_dir, &self.staging_dir_name, false)?;

            guard.bound = Some(BoundWinHandles {
                tauritavern_dir,
                tauritavern_id,
                staging_parent_dir,
                staging_parent_id,
                pull_dir_id,
                pull_dir_guard: Some(pull_dir_guard),
                tracked_files: HashMap::new(),
            });
            Ok(guard.bound.as_mut().expect("bound handles initialized"))
        }

        pub(crate) fn open_new_staged_file_blocking(
            self: &Arc<Self>,
        ) -> Result<OpenedStagedFile, SyncError> {
            let mut guard = self.lifecycle.lock().map_err(|_| {
                SyncError::Internal("Sync pull staging lifecycle lock poisoned".into())
            })?;
            let bound = self.ensure_bound_locked(&mut guard)?;
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let file_name = format!("{seq:08}.bin");
            let staged_path = self.staging_dir.join(&file_name);
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&staged_path)
                .map_err(|error| {
                    SyncError::Io(format!(
                        "Failed to create staged sync payload {}: {error}",
                        staged_path.display()
                    ))
                })?;
            let (file_id, attrs) = handle_file_info(&file).map_err(|error| {
                SyncError::Io(format!(
                    "Failed to inspect created staged sync payload {}: {error}",
                    staged_path.display()
                ))
            })?;
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                || (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
            {
                drop(file);
                let _ = std::fs::remove_file(&staged_path);
                return Err(SyncError::InvalidData(format!(
                    "Created staged sync payload is not a regular file: {}",
                    staged_path.display()
                )));
            }
            bound.tracked_files.insert(file_name.clone(), file_id);
            let reader: Arc<dyn SyncStagedPayloadReader> = Arc::new(BoundWinPayloadReader {
                workspace: Arc::clone(self),
                file_name: file_name.clone(),
                expected_identity: file_id,
            });
            Ok(OpenedStagedFile {
                file,
                file_name,
                staged_path,
                reader,
            })
        }

        pub(crate) fn unlink_staged_file_blocking(&self, file_name: &str) {
            let Ok(guard) = self.lifecycle.lock() else {
                return;
            };
            let Some(ref bound) = guard.bound else {
                return;
            };
            let Some(&expected_id) = bound.tracked_files.get(file_name) else {
                return;
            };
            if self.verify_live_ancestors_match(bound).is_err() {
                tracing::warn!(
                    file = file_name,
                    "Refusing to unlink partial staged file after staging directory identity mismatch"
                );
                return;
            }
            let target = self.staging_dir.join(file_name);
            match OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&target)
            {
                Ok(file) => {
                    if let Ok((actual_id, attrs)) = handle_file_info(&file)
                        && actual_id == expected_id
                        && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0
                        && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
                    {
                        drop(file);
                        if let Err(err) = std::fs::remove_file(&target)
                            && err.kind() != ErrorKind::NotFound
                        {
                            tracing::warn!(
                                file = file_name,
                                error = %err,
                                "Failed to unlink partial staged sync payload file"
                            );
                        }
                    } else {
                        tracing::warn!(
                            file = file_name,
                            "Refusing to unlink partial staged file whose Win32 identity changed"
                        );
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(
                        file = file_name,
                        error = %err,
                        "Failed to verify partial staged file before unlink"
                    );
                }
            }
        }

        fn read_bound_staged_file_blocking(
            &self,
            file_name: &str,
            expected_identity: WinFileIdentity,
        ) -> Result<Vec<u8>, DomainError> {
            let file = {
                let guard = self.lifecycle.lock().map_err(|_| {
                    DomainError::InternalError("Sync pull staging lifecycle lock poisoned".into())
                })?;
                if guard.closed {
                    return Err(DomainError::InvalidData(
                        "Cannot read staged sync payload after staging workspace closed".into(),
                    ));
                }
                let Some(ref bound) = guard.bound else {
                    return Err(DomainError::InvalidData(
                        "Staged sync workspace has no bound directory handle".into(),
                    ));
                };
                self.verify_live_ancestors_match(bound)
                    .map_err(|err| DomainError::InvalidData(err.to_string()))?;

                let path = self.staging_dir.join(file_name);
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(&path)
                    .map_err(|err| {
                        DomainError::InternalError(format!(
                            "Failed to open bound staged sync payload {}: {err}",
                            path.display()
                        ))
                    })?;
                let (actual_id, attrs) = handle_file_info(&file).map_err(|err| {
                    DomainError::InternalError(format!(
                        "Failed to query Win32 identity of staged sync payload {}: {err}",
                        path.display()
                    ))
                })?;
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                    || (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
                {
                    return Err(DomainError::InvalidData(format!(
                        "Refusing reparse-point or directory staged sync payload {}",
                        path.display()
                    )));
                }
                if actual_id != expected_identity {
                    return Err(DomainError::InvalidData(format!(
                        "Staged sync payload `{file_name}` was replaced before commit"
                    )));
                }
                file
            };

            let file_len = file
                .metadata()
                .map_err(|err| {
                    DomainError::InternalError(format!(
                        "Failed to inspect size of bound staged sync payload `{file_name}`: {err}"
                    ))
                })?
                .len();
            if file_len > self.max_staged_bytes {
                return Err(DomainError::InvalidData(format!(
                    "Staged sync payload `{file_name}` exceeds maximum allowed size ({file_len} > {} bytes)",
                    self.max_staged_bytes
                )));
            }

            let mut bytes = Vec::new();
            file.take(self.max_staged_bytes.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|err| {
                    DomainError::InternalError(format!(
                        "Failed to read bound staged sync payload `{file_name}`: {err}"
                    ))
                })?;
            if bytes.len() as u64 > self.max_staged_bytes {
                return Err(DomainError::InvalidData(format!(
                    "Staged sync payload `{file_name}` exceeds maximum allowed size ({} bytes)",
                    self.max_staged_bytes
                )));
            }
            Ok(bytes)
        }

        pub(crate) fn cleanup(&self) {
            let bound = match self.lifecycle.lock() {
                Ok(mut guard) => {
                    guard.closed = true;
                    guard.bound.take()
                }
                Err(_) => return,
            };
            let Some(mut bound) = bound else {
                return;
            };

            // Verify ancestor & pull-dir identities BEFORE touching the filesystem (P1-03-R).
            if let Err(err) = self.verify_live_ancestors_match(&bound) {
                tracing::warn!(
                    dir = %self.staging_dir_name,
                    error = %err,
                    "Refusing to remove sync pull staging directory after identity verification failed"
                );
                return;
            }

            // Delete ONLY tracked files whose live Win32 handle identity matches what we created
            // (P1-03-R2). Never fall through to unconditional recursive deletion when any tracked
            // file changed identity or any untracked file is present in the staging directory.
            let mut preserve_anomalous_dir = false;
            for (file_name, expected_id) in &bound.tracked_files {
                let target = self.staging_dir.join(file_name);
                match OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(&target)
                {
                    Ok(file) => {
                        if let Ok((actual_id, attrs)) = handle_file_info(&file)
                            && actual_id == *expected_id
                            && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0
                            && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
                        {
                            drop(file);
                            if let Err(err) = std::fs::remove_file(&target)
                                && err.kind() != ErrorKind::NotFound
                            {
                                preserve_anomalous_dir = true;
                                tracing::warn!(
                                    dir = %self.staging_dir_name,
                                    file = %file_name,
                                    error = %err,
                                    "Failed to unlink bound staged sync file during cleanup; preserving directory"
                                );
                            }
                        } else {
                            preserve_anomalous_dir = true;
                            tracing::warn!(
                                dir = %self.staging_dir_name,
                                file = %file_name,
                                "Skipping cleanup of staged sync file whose Win32 identity changed; preserving directory"
                            );
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => {
                        preserve_anomalous_dir = true;
                        tracing::warn!(
                            dir = %self.staging_dir_name,
                            file = %file_name,
                            error = %err,
                            "Failed to verify staged sync file identity before cleanup; preserving directory"
                        );
                    }
                }
            }

            // Detect any remaining entries (either skipped identity-mismatched files or untracked
            // external files) before releasing the directory guard.
            if !preserve_anomalous_dir {
                match std::fs::read_dir(&self.staging_dir) {
                    Ok(mut entries) => {
                        if entries.next().is_some() {
                            preserve_anomalous_dir = true;
                            tracing::warn!(
                                dir = %self.staging_dir_name,
                                "Detected untracked or remaining entries in sync pull staging directory; preserving directory"
                            );
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => {
                        preserve_anomalous_dir = true;
                        tracing::warn!(
                            dir = %self.staging_dir_name,
                            error = %err,
                            "Failed to verify sync pull staging directory is empty; preserving directory"
                        );
                    }
                }
            }

            // Release the non-delete-sharing handle and re-verify directory identity before any
            // rename or empty-directory removal.
            drop(bound.pull_dir_guard.take());
            if let Err(err) = self.verify_live_ancestors_match(&bound) {
                tracing::warn!(
                    dir = %self.staging_dir_name,
                    error = %err,
                    "Refusing to modify sync pull staging directory whose identity changed on close"
                );
                return;
            }

            if preserve_anomalous_dir {
                // Move the anomalous directory out of the `sync-pull-<uuid>` orphan-sweep namespace
                // (or drop a sibling `.preserve-<uuid>` marker in `.staging` if rename fails) so
                // future orphan sweeps never unconditionally delete the preserved files (P1-03-R2).
                let renamed = preserved_staging_dir_name(&self.staging_dir_name).is_some_and(
                    |preserved_name| {
                        let preserved_path = bound.staging_parent_dir.join(&preserved_name);
                        match std::fs::rename(&self.staging_dir, &preserved_path) {
                            Ok(()) => {
                                tracing::warn!(
                                    from = %self.staging_dir_name,
                                    to = %preserved_name,
                                    "Quarantined anomalous sync pull staging directory to prevent orphan sweep deletion"
                                );
                                true
                            }
                            Err(err) => {
                                tracing::warn!(
                                    from = %self.staging_dir_name,
                                    to = %preserved_name,
                                    error = %err,
                                    "Failed to rename anomalous sync pull staging directory; writing sibling preserve marker"
                                );
                                false
                            }
                        }
                    },
                );
                if !renamed
                    && let Some(marker_name) = preserve_marker_file_name(&self.staging_dir_name)
                {
                    let marker_path = bound.staging_parent_dir.join(&marker_name);
                    if let Err(err) = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&marker_path)
                        && err.kind() != ErrorKind::AlreadyExists
                    {
                        tracing::warn!(
                            dir = %self.staging_dir_name,
                            marker = %marker_name,
                            error = %err,
                            "Failed to create sibling preserve marker for anomalous sync pull staging directory"
                        );
                    }
                }
                return;
            }

            // Normal clean path: all verified tracked files were removed and directory is empty.
            // Use non-recursive `remove_dir` so even a last-moment untracked entry can never be
            // recursively deleted.
            if let Err(err) = std::fs::remove_dir(&self.staging_dir)
                && err.kind() != ErrorKind::NotFound
            {
                tracing::warn!(
                    dir = %self.staging_dir_name,
                    error = %err,
                    "Failed to remove empty bound sync pull staging directory"
                );
            }
            if let Ok(Some((_handle, staging_id))) =
                open_dir_no_reparse(&bound.staging_parent_dir, true)
                && staging_id == bound.staging_parent_id
            {
                drop(_handle);
                if let Err(err) = std::fs::remove_dir(&bound.staging_parent_dir)
                    && err.kind() != ErrorKind::NotFound
                    && err.kind() != ErrorKind::DirectoryNotEmpty
                {
                    tracing::warn!(
                        error = %err,
                        "Failed to prune empty `.staging` directory after pull cleanup"
                    );
                }
            }
        }
    }

    impl Drop for StagedPullWorkspace {
        fn drop(&mut self) {
            self.cleanup();
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use std::collections::HashMap;
    use std::io::{ErrorKind, Read as _};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use tt_domain::errors::DomainError;
    use tt_ports::sync::SyncStagedPayloadReader;
    use ttsync_core::error::SyncError;
    use uuid::Uuid;

    #[cfg(test)]
    use super::MAX_STAGED_RECORD_BYTES;
    use super::{
        OpenedStagedFile, SYNC_PULL_STAGING_PREFIX, SYNC_PULL_STAGING_ROOT_SEGMENTS,
        is_valid_sync_pull_staging_dir_name, preserve_marker_file_name,
    };

    const WORKSPACE_TOKEN_FILE: &str = ".workspace-token";

    fn verify_staging_segments_safe(
        sync_root: &Path,
        segments: &[&str],
    ) -> Result<PathBuf, SyncError> {
        let canon_root = std::fs::canonicalize(sync_root).map_err(|error| {
            SyncError::Io(format!(
                "Failed to canonicalize sync root {}: {error}",
                sync_root.display()
            ))
        })?;
        let mut cursor = sync_root.to_path_buf();
        for seg in segments {
            cursor.push(seg);
            match std::fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(SyncError::InvalidData(format!(
                            "Refusing to use non-directory or symlink sync staging path: {}",
                            cursor.display()
                        )));
                    }
                    let canon_cur = std::fs::canonicalize(&cursor).map_err(|error| {
                        SyncError::Io(format!(
                            "Failed to canonicalize sync staging path {}: {error}",
                            cursor.display()
                        ))
                    })?;
                    if !canon_cur.starts_with(&canon_root) {
                        return Err(SyncError::InvalidData(format!(
                            "Sync staging path escapes sync root: {}",
                            cursor.display()
                        )));
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(SyncError::Io(format!(
                        "Failed to inspect sync staging path {}: {error}",
                        cursor.display()
                    )));
                }
            }
        }
        let mut full = sync_root.to_path_buf();
        for seg in segments {
            full.push(seg);
        }
        Ok(full)
    }

    pub(crate) fn cleanup_orphan_sync_pull_staging_dirs(sync_root: &Path) -> Result<(), SyncError> {
        let staging_parent =
            verify_staging_segments_safe(sync_root, &SYNC_PULL_STAGING_ROOT_SEGMENTS)?;
        let entries = match std::fs::read_dir(&staging_parent) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(SyncError::Io(format!(
                    "Failed to read sync pull staging directory {}: {error}",
                    staging_parent.display()
                )));
            }
        };
        for entry in entries {
            let entry = entry.map_err(|error| {
                SyncError::Io(format!(
                    "Failed to iterate sync pull staging directory {}: {error}",
                    staging_parent.display()
                ))
            })?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !is_valid_sync_pull_staging_dir_name(name_str) {
                continue;
            }
            if let Some(marker_name) = preserve_marker_file_name(name_str)
                && std::fs::symlink_metadata(staging_parent.join(&marker_name)).is_ok()
            {
                tracing::warn!(
                    orphan = name_str,
                    marker = %marker_name,
                    "Preserving quarantined sync pull staging directory marked for protection"
                );
                continue;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() && !file_type.is_symlink() {
                if let Err(err) = std::fs::remove_dir_all(&path) {
                    tracing::warn!(
                        orphan = name_str,
                        error = %err,
                        "Failed to remove orphan sync pull staging directory; will retry on next sync"
                    );
                }
            }
        }
        if let Err(err) = std::fs::remove_dir(&staging_parent)
            && err.kind() != ErrorKind::NotFound
            && err.kind() != ErrorKind::DirectoryNotEmpty
        {
            tracing::warn!(
                error = %err,
                "Failed to prune empty sync pull staging root directory"
            );
        }
        Ok(())
    }

    #[derive(Default)]
    struct StagingLifecycle {
        token: Option<String>,
        tracked_files: HashMap<String, ()>,
        closed: bool,
    }

    #[derive(Debug)]
    struct TokenVerifiedPayloadReader {
        workspace: Arc<StagedPullWorkspace>,
        file_name: String,
    }

    impl SyncStagedPayloadReader for TokenVerifiedPayloadReader {
        fn read_bytes(&self) -> Result<Vec<u8>, DomainError> {
            self.workspace.read_staged_file_blocking(&self.file_name)
        }
    }

    pub(crate) struct StagedPullWorkspace {
        sync_root: PathBuf,
        staging_dir_name: String,
        staging_dir: PathBuf,
        max_staged_bytes: u64,
        lifecycle: Mutex<StagingLifecycle>,
        next_seq: AtomicU64,
    }

    impl std::fmt::Debug for StagedPullWorkspace {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("StagedPullWorkspace")
                .field("staging_dir", &self.staging_dir)
                .finish()
        }
    }

    impl StagedPullWorkspace {
        #[cfg(test)]
        pub(crate) fn new(sync_root: PathBuf) -> Self {
            Self::new_with_max_bytes(sync_root, MAX_STAGED_RECORD_BYTES)
        }

        pub(crate) fn new_with_max_bytes(sync_root: PathBuf, max_staged_bytes: u64) -> Self {
            let staging_dir_name = format!("{SYNC_PULL_STAGING_PREFIX}{}", Uuid::new_v4());
            let staging_dir = sync_root
                .join(SYNC_PULL_STAGING_ROOT_SEGMENTS[0])
                .join(SYNC_PULL_STAGING_ROOT_SEGMENTS[1])
                .join(&staging_dir_name);
            Self {
                sync_root,
                staging_dir_name,
                staging_dir,
                max_staged_bytes,
                lifecycle: Mutex::new(StagingLifecycle::default()),
                next_seq: AtomicU64::new(1),
            }
        }

        fn verify_token_matches(&self, expected_token: &str) -> Result<(), SyncError> {
            let segments = [
                SYNC_PULL_STAGING_ROOT_SEGMENTS[0],
                SYNC_PULL_STAGING_ROOT_SEGMENTS[1],
                self.staging_dir_name.as_str(),
            ];
            let _ = verify_staging_segments_safe(&self.sync_root, &segments)?;
            let token_path = self.staging_dir.join(WORKSPACE_TOKEN_FILE);
            let meta = std::fs::symlink_metadata(&token_path).map_err(|_| {
                SyncError::InvalidData(
                    "Sync pull staging workspace identity token missing or replaced".to_string(),
                )
            })?;
            if !meta.file_type().is_file() {
                return Err(SyncError::InvalidData(
                    "Sync pull staging workspace identity token is not a regular file".to_string(),
                ));
            }
            let actual = std::fs::read_to_string(&token_path).map_err(|err| {
                SyncError::Io(format!("Failed to read staging identity token: {err}"))
            })?;
            if actual != expected_token {
                return Err(SyncError::InvalidData(
                    "Sync pull staging directory was replaced concurrently".to_string(),
                ));
            }
            Ok(())
        }

        fn ensure_dir_verified_locked(
            &self,
            guard: &mut StagingLifecycle,
        ) -> Result<PathBuf, SyncError> {
            if guard.closed {
                return Err(SyncError::InvalidData(
                    "Refusing to stage payload into a closed sync pull workspace".to_string(),
                ));
            }
            if let Some(ref token) = guard.token {
                self.verify_token_matches(token)?;
                return Ok(self.staging_dir.clone());
            }
            let segments = [
                SYNC_PULL_STAGING_ROOT_SEGMENTS[0],
                SYNC_PULL_STAGING_ROOT_SEGMENTS[1],
                self.staging_dir_name.as_str(),
            ];
            let _ = verify_staging_segments_safe(&self.sync_root, &segments)?;
            std::fs::create_dir_all(&self.staging_dir).map_err(|error| {
                SyncError::Io(format!(
                    "Failed to create sync pull staging directory {}: {error}",
                    self.staging_dir.display()
                ))
            })?;
            let _ = verify_staging_segments_safe(&self.sync_root, &segments)?;
            let token = Uuid::new_v4().to_string();
            let token_path = self.staging_dir.join(WORKSPACE_TOKEN_FILE);
            std::fs::write(&token_path, token.as_bytes()).map_err(|error| {
                SyncError::Io(format!(
                    "Failed to write sync pull staging token {}: {error}",
                    token_path.display()
                ))
            })?;
            guard.token = Some(token);
            Ok(self.staging_dir.clone())
        }

        pub(crate) fn open_new_staged_file_blocking(
            self: &Arc<Self>,
        ) -> Result<OpenedStagedFile, SyncError> {
            let mut guard = self.lifecycle.lock().map_err(|_| {
                SyncError::Internal("Sync pull staging lifecycle lock poisoned".into())
            })?;
            let dir = self.ensure_dir_verified_locked(&mut guard)?;
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let file_name = format!("{seq:08}.bin");
            let staged_path = dir.join(&file_name);
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged_path)
                .map_err(|error| {
                    SyncError::Io(format!(
                        "Failed to create staged sync payload {}: {error}",
                        staged_path.display()
                    ))
                })?;
            let meta = file.metadata().map_err(|error| {
                SyncError::Io(format!(
                    "Failed to inspect created staged sync payload {}: {error}",
                    staged_path.display()
                ))
            })?;
            if !meta.file_type().is_file() {
                drop(file);
                let _ = std::fs::remove_file(&staged_path);
                return Err(SyncError::InvalidData(format!(
                    "Created staged sync payload is not a regular file: {}",
                    staged_path.display()
                )));
            }
            guard.tracked_files.insert(file_name.clone(), ());
            let reader: Arc<dyn SyncStagedPayloadReader> = Arc::new(TokenVerifiedPayloadReader {
                workspace: Arc::clone(self),
                file_name: file_name.clone(),
            });
            Ok(OpenedStagedFile {
                file,
                file_name,
                staged_path,
                reader,
            })
        }

        pub(crate) fn unlink_staged_file_blocking(&self, file_name: &str) {
            let Ok(guard) = self.lifecycle.lock() else {
                return;
            };
            let Some(ref token) = guard.token else {
                return;
            };
            if self.verify_token_matches(token).is_ok() {
                let target = self.staging_dir.join(file_name);
                if let Ok(meta) = std::fs::symlink_metadata(&target)
                    && meta.file_type().is_file()
                    && let Err(err) = std::fs::remove_file(&target)
                {
                    tracing::warn!(
                        file = file_name,
                        error = %err,
                        "Failed to unlink partial staged sync payload file"
                    );
                }
            }
        }

        fn read_staged_file_blocking(&self, file_name: &str) -> Result<Vec<u8>, DomainError> {
            let guard = self.lifecycle.lock().map_err(|_| {
                DomainError::InternalError("Sync pull staging lifecycle lock poisoned".into())
            })?;
            if guard.closed {
                return Err(DomainError::InvalidData(
                    "Cannot read staged sync payload after staging workspace closed".into(),
                ));
            }
            let Some(ref token) = guard.token else {
                return Err(DomainError::InvalidData(
                    "Staged sync workspace has not been initialized".into(),
                ));
            };
            self.verify_token_matches(token)
                .map_err(|err| DomainError::InvalidData(err.to_string()))?;
            let path = self.staging_dir.join(file_name);
            let meta = std::fs::symlink_metadata(&path).map_err(|err| {
                DomainError::InternalError(format!(
                    "Failed to inspect staged sync payload {}: {err}",
                    path.display()
                ))
            })?;
            if !meta.file_type().is_file() {
                return Err(DomainError::InvalidData(format!(
                    "Refusing non-regular staged sync payload {}",
                    path.display()
                )));
            }
            let file = std::fs::File::open(&path).map_err(|err| {
                DomainError::InternalError(format!(
                    "Failed to open staged sync payload {}: {err}",
                    path.display()
                ))
            })?;
            let handle_meta = file.metadata().map_err(|err| {
                DomainError::InternalError(format!(
                    "Failed to stat opened staged sync payload {}: {err}",
                    path.display()
                ))
            })?;
            if !handle_meta.file_type().is_file() {
                return Err(DomainError::InvalidData(format!(
                    "Opened staged sync payload is not a regular file: {}",
                    path.display()
                )));
            }
            let file_len = handle_meta.len();
            if file_len > self.max_staged_bytes {
                return Err(DomainError::InvalidData(format!(
                    "Staged sync payload `{file_name}` exceeds maximum allowed size ({file_len} > {} bytes)",
                    self.max_staged_bytes
                )));
            }
            let mut bytes = Vec::new();
            file.take(self.max_staged_bytes.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|err| {
                    DomainError::InternalError(format!(
                        "Failed to read staged sync payload {}: {err}",
                        path.display()
                    ))
                })?;
            if bytes.len() as u64 > self.max_staged_bytes {
                return Err(DomainError::InvalidData(format!(
                    "Staged sync payload `{file_name}` exceeds maximum allowed size ({} bytes)",
                    self.max_staged_bytes
                )));
            }
            Ok(bytes)
        }

        pub(crate) fn cleanup(&self) {
            let token = match self.lifecycle.lock() {
                Ok(mut guard) => {
                    guard.closed = true;
                    guard.token.take()
                }
                Err(_) => return,
            };
            let Some(token) = token else {
                return;
            };
            if self.verify_token_matches(&token).is_err() {
                tracing::warn!(
                    dir = %self.staging_dir_name,
                    "Refusing to remove sync pull staging directory after token verification failed"
                );
                return;
            }
            if let Err(err) = std::fs::remove_dir_all(&self.staging_dir) {
                tracing::warn!(
                    dir = %self.staging_dir_name,
                    error = %err,
                    "Failed to remove sync pull staging directory; will retry on next sync"
                );
            }
            if let Some(parent) = self.staging_dir.parent()
                && let Err(err) = std::fs::remove_dir(parent)
                && err.kind() != ErrorKind::NotFound
                && err.kind() != ErrorKind::DirectoryNotEmpty
            {
                tracing::warn!(
                    error = %err,
                    "Failed to prune empty sync pull staging root directory"
                );
            }
        }
    }

    impl Drop for StagedPullWorkspace {
        fn drop(&mut self) {
            self.cleanup();
        }
    }
}

pub(super) use imp::{StagedPullWorkspace, cleanup_orphan_sync_pull_staging_dirs};

#[cfg(test)]
mod tests {
    use super::{
        cleanup_orphan_sync_pull_staging_dirs, is_valid_sync_pull_staging_dir_name,
        preserve_marker_file_name, preserved_staging_dir_name,
    };

    #[test]
    fn orphan_cleanup_preserves_quarantined_and_marker_protected_staging_dirs() {
        let uuid_clean = "11111111-2222-4333-8444-555555555555";
        let uuid_marked = "66666666-7777-4888-8999-aaaaaaaaaaaa";
        let clean_name = format!("sync-pull-{uuid_clean}");
        let marked_name = format!("sync-pull-{uuid_marked}");
        let preserved_name =
            preserved_staging_dir_name(&marked_name).expect("preserved name derived from uuid");
        let marker_name =
            preserve_marker_file_name(&marked_name).expect("marker name derived from uuid");

        assert!(is_valid_sync_pull_staging_dir_name(&clean_name));
        assert!(is_valid_sync_pull_staging_dir_name(&marked_name));
        assert!(
            !is_valid_sync_pull_staging_dir_name(&preserved_name),
            "quarantined preserved dir name MUST NOT match orphan sweep pattern"
        );
        assert!(!is_valid_sync_pull_staging_dir_name("sync-pull-not-a-uuid"));

        let temp = tempfile::tempdir().unwrap();
        let staging_parent = temp.path().join("_tauritavern").join(".staging");

        // 1. Ordinary crashed orphan -> MUST be swept.
        let clean_dir = staging_parent.join(&clean_name);
        std::fs::create_dir_all(&clean_dir).unwrap();
        std::fs::write(clean_dir.join("00000001.bin"), b"crashed orphan").unwrap();

        // 2. Quarantined `preserved-sync-pull-<uuid>` dir -> MUST survive orphan sweep.
        let quarantined_dir = staging_parent.join(&preserved_name);
        std::fs::create_dir_all(&quarantined_dir).unwrap();
        std::fs::write(quarantined_dir.join("00000001.bin"), b"swapped file").unwrap();

        // 3. `sync-pull-<uuid>` dir with sibling `.preserve-<uuid>` marker -> MUST survive orphan sweep.
        let marked_dir = staging_parent.join(&marked_name);
        std::fs::create_dir_all(&marked_dir).unwrap();
        std::fs::write(marked_dir.join("00000001.bin"), b"protected swapped file").unwrap();
        std::fs::write(staging_parent.join(&marker_name), b"").unwrap();

        cleanup_orphan_sync_pull_staging_dirs(temp.path()).unwrap();

        assert!(!clean_dir.exists(), "ordinary crashed orphan must be swept");
        assert_eq!(
            std::fs::read(quarantined_dir.join("00000001.bin")).unwrap(),
            b"swapped file",
            "quarantined preserved-sync-pull-* dir must survive orphan sweep"
        );
        assert_eq!(
            std::fs::read(marked_dir.join("00000001.bin")).unwrap(),
            b"protected swapped file",
            "marker-protected sync-pull-* dir must survive orphan sweep"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_same_dir_symlink_and_inode_swap_fail_closed_on_read_and_commit() {
        use std::io::{Cursor, Write as _};
        use std::os::unix::fs::symlink;
        use std::sync::{Arc, Mutex};

        use tt_domain::errors::DomainError;
        use tt_ports::sync::{
            SyncPrimaryStorageProjection, SyncProjectedFile, SyncProjectedMutation,
        };
        use ttsync_client::ClientWorkspace;
        use ttsync_contract::dataset::{DATASET_POLICY_VERSION, DatasetSelection};
        use ttsync_contract::path::SyncPath;
        use ttsync_core::dataset::ResolvedDatasetPolicy;

        use super::StagedPullWorkspace;
        use crate::sync::workspace::{TauriTavernSyncWorkspace, empty_database_access};

        struct RecordingProjection(Mutex<Vec<(String, Vec<u8>)>>);
        impl SyncPrimaryStorageProjection for RecordingProjection {
            fn owns_sync_path(&self, relative_path: &str) -> bool {
                relative_path.starts_with("_lumen/records/chats/character/")
            }
            fn project_selected(
                &self,
                _include_path: &(dyn Fn(&str) -> bool + Sync),
                _holds_exclusive_lease: bool,
            ) -> Result<Vec<SyncProjectedFile>, DomainError> {
                Ok(Vec::new())
            }
            fn apply_mutations(
                &self,
                mutations: &[SyncProjectedMutation],
                _holds_exclusive_lease: bool,
            ) -> Result<(), DomainError> {
                let mut seen = self.0.lock().unwrap();
                for mutation in mutations {
                    if let SyncProjectedMutation::UpsertStaged {
                        relative_path,
                        staged_reader,
                        ..
                    } = mutation
                    {
                        let bytes = staged_reader
                            .as_ref()
                            .expect("bound staged reader")
                            .read_bytes()?;
                        seen.push((relative_path.clone(), bytes));
                    }
                }
                Ok(())
            }
        }

        let temp = tempfile::tempdir().expect("create sync root tempdir");
        let outside = tempfile::tempdir().expect("create outside tempdir");
        let outside_secret = outside.path().join("secret.txt");
        std::fs::write(&outside_secret, b"external-secret-payload").unwrap();

        // 1. Direct workspace test: replacing a staged file in the same directory with a symlink
        // (`ELOOP` via `O_NOFOLLOW`) fails closed and cleanup does not delete symlink target.
        {
            let workspace = Arc::new(StagedPullWorkspace::new(temp.path().to_path_buf()));
            let mut opened = workspace
                .open_new_staged_file_blocking()
                .expect("open staged file");
            opened.file.write_all(b"authentic-bytes").unwrap();
            drop(opened.file);

            std::fs::remove_file(&opened.staged_path).unwrap();
            symlink(&outside_secret, &opened.staged_path).unwrap();

            let err = opened
                .reader
                .read_bytes()
                .expect_err("symlink replacement in same directory must fail closed");
            assert!(
                matches!(err, DomainError::InvalidData(ref msg) if msg.contains("symlink")),
                "expected InvalidData symlink rejection, got {err:?}"
            );

            workspace.cleanup();
            assert_eq!(
                std::fs::read(&outside_secret).unwrap(),
                b"external-secret-payload",
                "cleanup must unlink symlink without modifying external target"
            );
        }

        // 2. Direct workspace test: replacing a staged file in the same directory with a
        // different-inode regular file fails closed via `(dev, ino)` verification.
        {
            let workspace = Arc::new(StagedPullWorkspace::new(temp.path().to_path_buf()));
            let mut opened = workspace
                .open_new_staged_file_blocking()
                .expect("open staged file");
            opened.file.write_all(b"authentic-bytes").unwrap();
            drop(opened.file);

            // Create sibling first, then rename over staged_path so both inodes exist concurrently
            // and the OS cannot reuse the original inode number.
            let forged_tmp = opened.staged_path.with_file_name("forged-other-inode.bin");
            std::fs::write(&forged_tmp, b"forged-replacement").unwrap();
            std::fs::rename(&forged_tmp, &opened.staged_path).unwrap();

            let err = opened
                .reader
                .read_bytes()
                .expect_err("different-inode replacement in same directory must fail closed");
            assert!(
                matches!(err, DomainError::InvalidData(ref msg) if msg.contains("replaced")),
                "expected InvalidData inode-replacement rejection, got {err:?}"
            );

            workspace.cleanup();
        }

        // 3. End-to-end `TauriTavernSyncWorkspace::commit()` fails closed for both symlink and
        // different-inode regular file swaps in the same pull directory, applying zero mutations.
        let policy = ResolvedDatasetPolicy::from_selection(&DatasetSelection::new(
            DATASET_POLICY_VERSION,
            vec!["chat.character.history".to_string()],
        ))
        .unwrap();
        let chat_path =
            SyncPath::new("_lumen/records/chats/character/alice__swap.lrec.zst".to_string())
                .unwrap();
        let staging_parent = temp.path().join("_tauritavern").join(".staging");

        for replace_with_symlink in [true, false] {
            let projection = Arc::new(RecordingProjection(Mutex::new(Vec::new())));
            let ws = Arc::new(
                TauriTavernSyncWorkspace::new(temp.path().to_path_buf(), empty_database_access())
                    .with_projection(Some(projection.clone())),
            );
            let prepared = ws.prepare(policy.clone(), true).await.unwrap();
            let mut cursor = Cursor::new(b"authentic-commit-payload".to_vec());
            prepared
                .write_file(&chat_path, &mut cursor, 1_000)
                .await
                .unwrap();

            let pull_dir = std::fs::read_dir(&staging_parent)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.is_dir())
                .expect("active pull staging dir");
            let staged_file = pull_dir.join("00000001.bin");
            if replace_with_symlink {
                std::fs::remove_file(&staged_file).unwrap();
                symlink(&outside_secret, &staged_file).unwrap();
            } else {
                let replacement = pull_dir.join("replacement-other-inode.bin");
                std::fs::write(&replacement, b"forged-commit-payload").unwrap();
                std::fs::rename(&replacement, &staged_file).unwrap();
            }

            assert!(
                prepared.commit().await.is_err(),
                "commit must fail closed (replace_with_symlink={replace_with_symlink})"
            );
            assert!(
                projection.0.lock().unwrap().is_empty(),
                "tampered staged payload must never be committed to projection"
            );
            assert_eq!(
                std::fs::read(&outside_secret).unwrap(),
                b"external-secret-payload"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_nested_orphan_cleanup_unlinks_external_dir_symlink_without_deleting_target() {
        use std::os::unix::fs::symlink;

        let sync_root = tempfile::tempdir().expect("create sync root");
        let outside = tempfile::tempdir().expect("create external dir");
        let victim_dir = outside.path().join("victim-dir");
        std::fs::create_dir_all(&victim_dir).unwrap();
        let victim_file = victim_dir.join("precious.txt");
        std::fs::write(&victim_file, b"keep-external-contents").unwrap();

        let staging_parent = sync_root.path().join("_tauritavern").join(".staging");
        let orphan_dir = staging_parent.join("sync-pull-22222222-3333-4444-8555-666666666666");
        let nested_dir = orphan_dir.join("nested").join("deeper");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(nested_dir.join("stale.bin"), b"stale").unwrap();
        symlink(&victim_dir, nested_dir.join("escape-dir-link")).unwrap();

        cleanup_orphan_sync_pull_staging_dirs(sync_root.path()).expect("cleanup orphan dir");

        assert!(!orphan_dir.exists(), "orphan staging dir must be removed");
        assert!(
            !staging_parent.exists(),
            "empty .staging parent should be pruned after orphan removal"
        );
        assert!(victim_dir.is_dir(), "external directory must remain intact");
        assert_eq!(
            std::fs::read(&victim_file).unwrap(),
            b"keep-external-contents",
            "nested symlink inside orphan dir must be unlinked without deleting target contents"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_staging_read_and_write_after_cleanup_return_invalid_data() {
        use std::io::Write as _;
        use std::sync::Arc;

        use tt_domain::errors::DomainError;
        use ttsync_core::error::SyncError;

        use super::StagedPullWorkspace;

        let temp = tempfile::tempdir().expect("create sync root");
        let workspace = Arc::new(StagedPullWorkspace::new(temp.path().to_path_buf()));

        let mut opened = workspace
            .open_new_staged_file_blocking()
            .expect("open staged file before cleanup");
        opened.file.write_all(b"staged-before-close").unwrap();
        drop(opened.file);
        assert_eq!(
            opened
                .reader
                .read_bytes()
                .expect("read before cleanup succeeds"),
            b"staged-before-close"
        );

        workspace.cleanup();

        let read_err = opened
            .reader
            .read_bytes()
            .expect_err("read after cleanup must fail");
        assert!(
            matches!(read_err, DomainError::InvalidData(_)),
            "expected DomainError::InvalidData after cleanup, got {read_err:?}"
        );

        let write_err = workspace
            .open_new_staged_file_blocking()
            .err()
            .expect("write after cleanup must fail");
        assert!(
            matches!(write_err, SyncError::InvalidData(_)),
            "expected SyncError::InvalidData after cleanup, got {write_err:?}"
        );
        assert!(
            !temp.path().join("_tauritavern").join(".staging").exists(),
            "failed write after cleanup must not recreate .staging"
        );

        // A workspace closed before ever staging any files must also reject writes with InvalidData.
        let uninitialized = Arc::new(StagedPullWorkspace::new(temp.path().to_path_buf()));
        uninitialized.cleanup();
        let uninit_err = uninitialized
            .open_new_staged_file_blocking()
            .err()
            .expect("write after cleanup on fresh workspace must fail");
        assert!(
            matches!(uninit_err, SyncError::InvalidData(_)),
            "expected SyncError::InvalidData on closed fresh workspace, got {uninit_err:?}"
        );
    }

    #[test]
    fn staged_reader_enforces_max_staged_record_bytes_before_reading_into_ram() {
        use std::io::Write as _;
        use std::sync::Arc;

        use tt_domain::errors::DomainError;

        use super::{MAX_STAGED_RECORD_BYTES, StagedPullWorkspace};

        assert_eq!(MAX_STAGED_RECORD_BYTES, 257 * 1024 * 1024);

        let temp = tempfile::tempdir().expect("create sync root");
        let workspace = Arc::new(StagedPullWorkspace::new_with_max_bytes(
            temp.path().to_path_buf(),
            512,
        ));

        let mut ok_file = workspace
            .open_new_staged_file_blocking()
            .expect("open staged file at cap");
        let exact_payload = vec![b'x'; 512];
        ok_file.file.write_all(&exact_payload).unwrap();
        drop(ok_file.file);
        assert_eq!(
            ok_file.reader.read_bytes().expect("exact cap must succeed"),
            exact_payload
        );

        let mut over_file = workspace
            .open_new_staged_file_blocking()
            .expect("open oversized staged file");
        over_file.file.write_all(&vec![b'y'; 513]).unwrap();
        drop(over_file.file);
        let err = over_file
            .reader
            .read_bytes()
            .expect_err("staged file exceeding max_staged_bytes must fail before read_to_end");
        assert!(
            matches!(err, DomainError::InvalidData(ref msg) if msg.contains("exceeds maximum allowed size")),
            "expected InvalidData size rejection, got {err:?}"
        );

        workspace.cleanup();
    }
}
