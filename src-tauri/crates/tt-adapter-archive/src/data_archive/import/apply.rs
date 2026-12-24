use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tt_domain::errors::DomainError;
use tt_domain::models::data_archive::{DataArchiveImportFailure, DataArchiveLocalMutationSummary};
use tt_ports::database::{
    SQLITE_CLEANUP_CLAIMS_DIR, SQLITE_IMPORT_CANDIDATE_FILE, SQLITE_IMPORT_PREVIOUS_FILE,
    SQLITE_IMPORT_STATE_FILE, is_sqlite_import_recovery_file,
};

use crate::archive_executor::ImportedStoragePhase;
use crate::data_archive::shared::{
    ByteProgress, COPY_BUFFER_BYTES, cleanup_directory_sync, copy_stream_with_cancel,
    ensure_not_cancelled, internal_error, read_directory_sorted,
};

pub(super) fn reject_sqlite_import_recovery_conflicts(
    normalized_root: &Path,
    data_root: &Path,
) -> Result<(), DomainError> {
    let target_private = data_root.join("_tauritavern");
    if target_private.join(SQLITE_IMPORT_STATE_FILE).exists()
        || target_private.join(SQLITE_IMPORT_PREVIOUS_FILE).exists()
    {
        return Err(DomainError::InternalError(format!(
            "Refusing to apply archive overlay while pending SQLite import recovery artifacts exist under {}; restart to recover first",
            target_private.display()
        )));
    }
    let staged_private = normalized_root.join("_tauritavern");
    if staged_private.is_dir() {
        for entry in read_directory_sorted(&staged_private)? {
            if let Some(name) = entry.file_name().to_str()
                && (is_sqlite_import_recovery_file(name) || name == SQLITE_CLEANUP_CLAIMS_DIR)
            {
                return Err(DomainError::InvalidData(format!(
                    "Refusing to apply archive containing forbidden SQLite import recovery artifact '_tauritavern/{name}'"
                )));
            }
        }
    }
    Ok(())
}

pub fn apply_overlay(
    normalized_root: &Path,
    data_root: &Path,
    total_bytes: u64,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
) -> Result<DataArchiveLocalMutationSummary, DataArchiveImportFailure> {
    let mut local_applied = DataArchiveLocalMutationSummary::default();
    if let Err(error) = reject_sqlite_import_recovery_conflicts(normalized_root, data_root) {
        return Err(DataArchiveImportFailure::new(error, local_applied));
    }
    if !data_root.exists() {
        fs::create_dir_all(data_root).map_err(|error| {
            DataArchiveImportFailure::new(
                internal_error(
                    "Failed to create data root directory before applying overlay",
                    error,
                ),
                local_applied,
            )
        })?;
        local_applied.mark_target_changed();
    }

    let mut copy_buffer = vec![0u8; COPY_BUFFER_BYTES];
    let mut progress = ByteProgress::new(total_bytes, 92.0, 99.0);
    if let Err(error) = apply_directory_recursive(
        normalized_root,
        data_root,
        &data_root.join("_tauritavern/databases"),
        &mut copy_buffer,
        &mut progress,
        report_progress,
        &mut local_applied,
        is_cancelled,
    ) {
        return Err(DataArchiveImportFailure::new(error, local_applied));
    }

    progress.complete("applying", "Merge completed", report_progress);
    Ok(local_applied)
}

#[allow(clippy::too_many_arguments)]
fn apply_directory_recursive(
    source_directory: &Path,
    target_directory: &Path,
    database_root: &Path,
    copy_buffer: &mut [u8],
    progress: &mut ByteProgress,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    local_applied: &mut DataArchiveLocalMutationSummary,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), DomainError> {
    for entry in read_directory_sorted(source_directory)? {
        ensure_not_cancelled(is_cancelled)?;

        let source_path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| internal_error("Failed to read normalized entry type", error))?;
        let target_path = target_directory.join(entry.file_name());

        if file_type.is_dir() {
            if target_directory.file_name().and_then(|n| n.to_str()) == Some("_tauritavern")
                && entry.file_name().to_str() == Some(SQLITE_CLEANUP_CLAIMS_DIR)
            {
                continue;
            }
            if target_directory == database_root {
                replace_database_directory(
                    &source_path,
                    &target_path,
                    database_root,
                    copy_buffer,
                    progress,
                    report_progress,
                    local_applied,
                    is_cancelled,
                )?;
                continue;
            }
            ensure_target_directory(&target_path, local_applied)?;
            apply_directory_recursive(
                &source_path,
                &target_path,
                database_root,
                copy_buffer,
                progress,
                report_progress,
                local_applied,
                is_cancelled,
            )?;
            continue;
        }

        if !file_type.is_file() {
            continue;
        }

        // Never import stale SQLite sidecar files, and defer `library.db` itself to the
        // dedicated rollback-protected publish step after all other overlay files succeed.
        if let Some(name) = entry.file_name().to_str()
            && target_directory.file_name().and_then(|n| n.to_str()) == Some("_tauritavern")
            && (matches!(
                name,
                "library.db"
                    | "library.db-wal"
                    | "library.db-shm"
                    | "library.db-journal"
                    | SQLITE_CLEANUP_CLAIMS_DIR
            ) || is_sqlite_import_recovery_file(name))
        {
            continue;
        }

        if let Some(parent) = target_path.parent()
            && !parent.exists()
        {
            fs::create_dir_all(parent).map_err(|error| {
                internal_error("Failed to create overlay parent directory", error)
            })?;
            local_applied.mark_target_changed();
        }

        move_or_copy_file_into_place(
            &source_path,
            &target_path,
            copy_buffer,
            progress,
            report_progress,
            local_applied,
            is_cancelled,
        )?;
    }

    Ok(())
}

/// A database and its sidecars are one restore unit. Stage beside the destination
/// so cancellation/copy errors leave the previous database intact, including when
/// the archive workspace and data root are on different filesystems.
#[allow(clippy::too_many_arguments)]
fn replace_database_directory(
    source_path: &Path,
    target_path: &Path,
    database_root: &Path,
    copy_buffer: &mut [u8],
    progress: &mut ByteProgress,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    local_applied: &mut DataArchiveLocalMutationSummary,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), DomainError> {
    let staged_path = overlay_temp_path(target_path);
    fs::create_dir(&staged_path)
        .map_err(|error| internal_error("Failed to stage database import", error))?;
    let mut staged = DataArchiveLocalMutationSummary::default();
    let result = apply_directory_recursive(
        source_path,
        &staged_path,
        database_root,
        copy_buffer,
        progress,
        report_progress,
        &mut staged,
        is_cancelled,
    )
    .and_then(|()| ensure_not_cancelled(is_cancelled))
    .and_then(|()| replace_directory(&staged_path, target_path, local_applied));
    if result.is_err() {
        cleanup_directory_sync(&staged_path);
    }
    result?;
    local_applied.files_written = local_applied
        .files_written
        .saturating_add(staged.files_written);
    local_applied.bytes_written = local_applied
        .bytes_written
        .saturating_add(staged.bytes_written);
    local_applied.mark_target_changed();
    Ok(())
}

fn replace_directory(
    staged_path: &Path,
    target_path: &Path,
    local_applied: &mut DataArchiveLocalMutationSummary,
) -> Result<(), DomainError> {
    let previous_path = overlay_temp_path(target_path);
    let had_previous = target_path.exists();
    if had_previous {
        fs::rename(target_path, &previous_path)
            .map_err(|error| internal_error("Failed to move previous database aside", error))?;
    }
    if let Err(error) = fs::rename(staged_path, target_path) {
        if had_previous && let Err(restore_error) = fs::rename(&previous_path, target_path) {
            local_applied.mark_target_changed();
            return Err(DomainError::InternalError(format!(
                "Database import failed: {error}; restoring the previous database failed: \
                 {restore_error}; previous data remains at {}",
                previous_path.display()
            )));
        }
        return Err(internal_error("Failed to publish imported database", error));
    }
    if had_previous {
        if previous_path.is_dir() {
            cleanup_directory_sync(&previous_path);
        } else {
            cleanup_temp_file(&previous_path);
        }
    }
    Ok(())
}

fn ensure_target_directory(
    target_path: &Path,
    local_applied: &mut DataArchiveLocalMutationSummary,
) -> Result<(), DomainError> {
    if target_path.is_file() {
        fs::remove_file(target_path).map_err(|error| {
            internal_error(
                "Failed to replace file with directory while applying overlay",
                error,
            )
        })?;
        local_applied.mark_target_changed();
    }

    if !target_path.is_dir() {
        fs::create_dir_all(target_path)
            .map_err(|error| internal_error("Failed to create overlay directory", error))?;
        local_applied.mark_target_changed();
    }

    Ok(())
}

fn move_or_copy_file_into_place(
    source_path: &Path,
    target_path: &Path,
    copy_buffer: &mut [u8],
    progress: &mut ByteProgress,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    local_applied: &mut DataArchiveLocalMutationSummary,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), DomainError> {
    let source_size = source_path
        .metadata()
        .map_err(|error| internal_error("Failed to read normalized source metadata", error))?
        .len();
    let temp_path = overlay_temp_path(target_path);
    let copied = match fs::rename(source_path, &temp_path) {
        Ok(()) => false,
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            copy_file_to_temp(
                source_path,
                &temp_path,
                copy_buffer,
                progress,
                report_progress,
                is_cancelled,
            )?;
            true
        }
        Err(error) => {
            return Err(internal_error(
                "Failed to move normalized source file into place",
                error,
            ));
        }
    };

    if let Err(error) = ensure_not_cancelled(is_cancelled) {
        cleanup_temp_file(&temp_path);
        return Err(error);
    }

    replace_temp_file(&temp_path, target_path, local_applied)?;
    local_applied.record_file_written(source_size);
    if !copied {
        progress.advance(
            source_size,
            "applying",
            "Merging data directory",
            report_progress,
        );
    }

    Ok(())
}

fn copy_file_to_temp(
    source_path: &Path,
    temp_path: &Path,
    copy_buffer: &mut [u8],
    progress: &mut ByteProgress,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), DomainError> {
    let mut reader = File::open(source_path)
        .map_err(|error| internal_error("Failed to open normalized source file", error))?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_path)
        .map_err(|error| internal_error("Failed to create overlay temp file", error))?;

    let mut on_bytes_copied = |bytes| {
        progress.advance(bytes, "applying", "Merging data directory", report_progress);
    };
    if let Err(error) = copy_stream_with_cancel(
        &mut reader,
        &mut writer,
        copy_buffer,
        is_cancelled,
        &mut on_bytes_copied,
        "Failed to read normalized source file",
        "Failed to write overlay temp file",
    ) {
        drop(writer);
        cleanup_temp_file(temp_path);
        return Err(error);
    }

    if let Err(error) = writer.flush() {
        drop(writer);
        cleanup_temp_file(temp_path);
        return Err(internal_error("Failed to flush overlay temp file", error));
    }

    Ok(())
}

fn overlay_temp_path(target_path: &Path) -> PathBuf {
    target_path.with_file_name(format!(
        ".tauritavern-import-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ))
}

fn replace_temp_file(
    temp_path: &Path,
    target_path: &Path,
    local_applied: &mut DataArchiveLocalMutationSummary,
) -> Result<(), DomainError> {
    let target_existed = target_path.exists();

    if target_path.is_dir() {
        if let Err(error) = fs::remove_dir_all(target_path) {
            cleanup_temp_file(temp_path);
            return Err(internal_error(
                "Failed to replace directory with file while applying overlay",
                error,
            ));
        }
        local_applied.mark_target_changed();
    }

    match fs::rename(temp_path, target_path) {
        Ok(()) => Ok(()),
        Err(error) => {
            if target_existed && !target_path.exists() {
                local_applied.mark_target_changed();
            }
            cleanup_temp_file(temp_path);
            Err(internal_error(
                "Failed to replace overlay output file",
                error,
            ))
        }
    }
}

fn cleanup_temp_file(temp_path: &Path) {
    if let Err(error) = fs::remove_file(temp_path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            "Failed to clean up overlay temp file {}: {}",
            temp_path.display(),
            error
        );
    }
}

fn remove_sqlite_sidecars(private_root: &Path) {
    for sidecar in ["library.db-wal", "library.db-shm", "library.db-journal"] {
        let p = private_root.join(sidecar);
        if p.exists() {
            let _ = fs::remove_file(&p);
        }
    }
}

fn write_import_state_atomic(
    state_path: &Path,
    phase: &str,
    had_previous: bool,
) -> Result<(), DomainError> {
    let payload = serde_json::json!({
        "phase": phase,
        "had_previous": had_previous,
    })
    .to_string();
    let temp = overlay_temp_path(state_path);
    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(payload.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_res {
        cleanup_temp_file(&temp);
        return Err(internal_error(
            "Failed to persist library.db import publish state",
            error,
        ));
    }
    if let Err(error) = fs::rename(&temp, state_path) {
        cleanup_temp_file(&temp);
        return Err(internal_error(
            "Failed to publish library.db import state marker",
            error,
        ));
    }
    Ok(())
}

/// Atomically publishes a pre-validated staged `library.db` into `data_root/_tauritavern/library.db`
/// using a crash-recoverable two-phase publish protocol (`library.db.import-state.json` +
/// fixed `library.db.import-prev` / `library.db.import-candidate` siblings).
///
/// - If the process crashes at any point between moving the old DB and clearing the state
///   marker after `finalize`, `recover_interrupted_sqlite_import` restores the original
///   `library.db` BEFORE SQLite can ever auto-create an empty database on next launch.
/// - On cancellation, swap failure, or `finalize` failure, the previous `library.db` is
///   restored byte-for-byte and reopened via `finalize(data_root, true)`, propagating
///   any restore or reopen failure details without swallowing errors.
#[allow(clippy::too_many_arguments)]
pub(super) fn publish_sqlite_with_rollback(
    staged_sqlite_path: &Path,
    data_root: &Path,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    local_applied: &mut DataArchiveLocalMutationSummary,
    finalize: Option<&super::FinalizeImportedStorageFn>,
    swap_started: &mut bool,
) -> Result<(), DomainError> {
    publish_sqlite_with_rollback_impl(
        staged_sqlite_path,
        data_root,
        report_progress,
        is_cancelled,
        local_applied,
        finalize,
        swap_started,
        &|path: &Path| fs::remove_file(path),
    )
}

#[allow(clippy::too_many_arguments)]
fn publish_sqlite_with_rollback_impl(
    staged_sqlite_path: &Path,
    data_root: &Path,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    local_applied: &mut DataArchiveLocalMutationSummary,
    finalize: Option<&super::FinalizeImportedStorageFn>,
    swap_started: &mut bool,
    remove_state: &dyn Fn(&Path) -> io::Result<()>,
) -> Result<(), DomainError> {
    ensure_not_cancelled(is_cancelled)?;

    let source_size = staged_sqlite_path
        .metadata()
        .map_err(|error| internal_error("Failed to read staged library.db metadata", error))?
        .len();
    let private_root = data_root.join("_tauritavern");
    if !private_root.exists() {
        fs::create_dir_all(&private_root)
            .map_err(|error| internal_error("Failed to create _tauritavern directory", error))?;
    }

    let live_db = private_root.join("library.db");
    let candidate_db = private_root.join(SQLITE_IMPORT_CANDIDATE_FILE);
    let previous_db = private_root.join(SQLITE_IMPORT_PREVIOUS_FILE);
    let state_path = private_root.join(SQLITE_IMPORT_STATE_FILE);

    if state_path.exists() || previous_db.exists() {
        return Err(DomainError::InternalError(format!(
            "Refusing to overwrite pending SQLite import recovery artifacts under {}; restart to recover first",
            private_root.display()
        )));
    }
    if candidate_db.exists() {
        cleanup_temp_file(&candidate_db);
    }

    let mut copy_buffer = vec![0u8; COPY_BUFFER_BYTES];
    let mut progress = ByteProgress::new(source_size, 99.0, 99.5);

    match fs::rename(staged_sqlite_path, &candidate_db) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            copy_file_to_temp(
                staged_sqlite_path,
                &candidate_db,
                &mut copy_buffer,
                &mut progress,
                report_progress,
                is_cancelled,
            )?;
        }
        Err(error) => {
            return Err(internal_error(
                "Failed to stage library.db beside target",
                error,
            ));
        }
    }

    if let Err(error) = ensure_not_cancelled(is_cancelled) {
        cleanup_temp_file(&candidate_db);
        return Err(error);
    }

    let had_previous = live_db.is_file();
    // Persist state marker BEFORE moving live_db so any crash before verification
    // completes is deterministically recoverable on next startup.
    if let Err(error) = write_import_state_atomic(&state_path, "swapping", had_previous) {
        cleanup_temp_file(&candidate_db);
        return Err(error);
    }
    *swap_started = true;

    if had_previous && let Err(error) = fs::rename(&live_db, &previous_db) {
        cleanup_temp_file(&state_path);
        cleanup_temp_file(&candidate_db);
        *swap_started = false;
        return Err(internal_error(
            "Failed to preserve existing library.db before import publish",
            error,
        ));
    }

    remove_sqlite_sidecars(&private_root);

    if let Err(error) = fs::rename(&candidate_db, &live_db) {
        cleanup_temp_file(&candidate_db);
        let mut recovery_errors = Vec::<String>::new();
        let mut restored_ok = true;
        if had_previous && let Err(restore_err) = fs::rename(&previous_db, &live_db) {
            restored_ok = false;
            local_applied.mark_target_changed();
            recovery_errors.push(format!(
                "restoring previous library.db from {} failed: {restore_err}",
                previous_db.display()
            ));
        }
        let mut state_cleared = false;
        if restored_ok {
            match remove_state(&state_path) {
                Ok(()) => state_cleared = true,
                Err(rm_err) if rm_err.kind() == io::ErrorKind::NotFound => state_cleared = true,
                Err(rm_err) => {
                    local_applied.mark_target_changed();
                    recovery_errors.push(format!("clearing import state marker failed: {rm_err}"));
                }
            }
            if state_cleared
                && had_previous
                && let Some(f) = finalize
                && let Err(reopen_err) = f(data_root, ImportedStoragePhase::ReopenAndVerify)
            {
                local_applied.mark_target_changed();
                recovery_errors.push(format!(
                    "reopening restored library.db failed: {reopen_err}"
                ));
            }
        }
        if !recovery_errors.is_empty() {
            let detail = format!(
                "Failed to publish imported library.db: {error}; recovery failed: {} (artifacts: live={}, previous={}, state={})",
                recovery_errors.join("; "),
                live_db.display(),
                previous_db.display(),
                state_path.display(),
            );
            if let Some(f) = finalize {
                let _ = f(data_root, ImportedStoragePhase::QuarantineWrites(&detail));
            }
            return Err(DomainError::InternalError(detail));
        }
        return Err(internal_error(
            "Failed to publish imported library.db",
            error,
        ));
    }

    if let Err(state_err) = write_import_state_atomic(&state_path, "verifying", had_previous) {
        return rollback_unverified_publish(
            state_err,
            &private_root,
            &live_db,
            &previous_db,
            &state_path,
            had_previous,
            false,
            data_root,
            local_applied,
            finalize,
            remove_state,
        );
    }

    let finalize_result = if let Some(f) = finalize {
        f(data_root, ImportedStoragePhase::ReopenAndVerify)
    } else {
        Ok(())
    };

    if let Err(error) = finalize_result {
        return rollback_unverified_publish(
            error,
            &private_root,
            &live_db,
            &previous_db,
            &state_path,
            had_previous,
            true,
            data_root,
            local_applied,
            finalize,
            remove_state,
        );
    }

    // Single durable commit point: removing `library.db.import-state.json` is the
    // sole transition that makes the candidate DB permanent across restarts.
    // While this still executes under the exclusive maintenance lock, failure MUST
    // roll back to the previous DB (or quarantine all writes if rollback also fails)
    // before the lock can be released.
    if let Err(error) = remove_state(&state_path)
        && error.kind() != io::ErrorKind::NotFound
    {
        local_applied.mark_target_changed();
        let commit_err = internal_error(
            "Failed to clear import publish state marker to commit library.db",
            error,
        );
        return rollback_unverified_publish(
            commit_err,
            &private_root,
            &live_db,
            &previous_db,
            &state_path,
            had_previous,
            true,
            data_root,
            local_applied,
            finalize,
            remove_state,
        );
    }
    if had_previous {
        cleanup_temp_file(&previous_db);
    }
    local_applied.record_file_written(source_size);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn rollback_unverified_publish(
    original_error: DomainError,
    private_root: &Path,
    live_db: &Path,
    previous_db: &Path,
    state_path: &Path,
    had_previous: bool,
    close_candidate_first: bool,
    data_root: &Path,
    local_applied: &mut DataArchiveLocalMutationSummary,
    finalize: Option<&super::FinalizeImportedStorageFn>,
    remove_state: &dyn Fn(&Path) -> io::Result<()>,
) -> Result<(), DomainError> {
    let mut recovery_errors = Vec::<String>::new();
    if close_candidate_first
        && let Some(f) = finalize
        && let Err(close_err) = f(data_root, ImportedStoragePhase::CloseForRollback)
    {
        local_applied.mark_target_changed();
        recovery_errors.push(format!(
            "closing uncommitted library.db before rollback failed: {close_err}"
        ));
    }

    if recovery_errors.is_empty() {
        remove_sqlite_sidecars(private_root);
        if let Err(rm_err) = fs::remove_file(live_db)
            && rm_err.kind() != io::ErrorKind::NotFound
        {
            local_applied.mark_target_changed();
            recovery_errors.push(format!(
                "removing unverified library.db {} failed: {rm_err}",
                live_db.display()
            ));
        }
    }

    let mut restored_ok = recovery_errors.is_empty();
    if had_previous
        && restored_ok
        && let Err(restore_err) = fs::rename(previous_db, live_db)
    {
        restored_ok = false;
        local_applied.mark_target_changed();
        recovery_errors.push(format!(
            "restoring previous library.db from {} failed: {restore_err}",
            previous_db.display()
        ));
    }

    let mut state_cleared = false;
    if restored_ok {
        match remove_state(state_path) {
            Ok(()) => state_cleared = true,
            Err(rm_state_err) if rm_state_err.kind() == io::ErrorKind::NotFound => {
                state_cleared = true;
            }
            Err(rm_state_err) => {
                local_applied.mark_target_changed();
                recovery_errors.push(format!(
                    "clearing import state marker failed: {rm_state_err}"
                ));
            }
        }
        if state_cleared
            && had_previous
            && let Some(f) = finalize
            && let Err(reopen_err) = f(data_root, ImportedStoragePhase::ReopenAndVerify)
        {
            local_applied.mark_target_changed();
            recovery_errors.push(format!(
                "reopening restored previous library.db failed: {reopen_err}"
            ));
        }
    }

    if !recovery_errors.is_empty() {
        let detail = format!(
            "Imported library.db publish failed: {original_error}; rollback/recovery errors: {} (artifacts: live={}, previous={}, state={})",
            recovery_errors.join("; "),
            live_db.display(),
            previous_db.display(),
            state_path.display(),
        );
        if let Some(f) = finalize {
            let _ = f(data_root, ImportedStoragePhase::QuarantineWrites(&detail));
        }
        return Err(DomainError::InternalError(detail));
    }
    Err(original_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn assert_no_overlay_temp_files(dir: &std::path::Path) {
        let has_temp = std::fs::read_dir(dir)
            .expect("read temp parent")
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".tauritavern-import-")
            });
        assert!(!has_temp, "overlay temp file should be cleaned up");
    }

    #[test]
    fn database_restore_replaces_the_file_group_without_touching_other_namespaces() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let normalized_root = temp.path().join("normalized");
        let data_root = temp.path().join("data");
        let relative = "_tauritavern/databases/db-memory";
        let source = normalized_root.join(relative);
        let target = data_root.join(relative);
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        for name in ["database.tdb", "database.tdb.vec"] {
            fs::write(source.join(name), b"new").unwrap();
            fs::write(target.join(name), b"old").unwrap();
        }
        fs::write(target.join("database.tdb.text"), b"stale index").unwrap();
        let other = data_root.join("_tauritavern/databases/db-other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("database.tdb"), b"keep").unwrap();

        let summary = apply_overlay(&normalized_root, &data_root, 6, &mut |_, _, _| {}, &|| {
            false
        })
        .unwrap();

        assert_eq!(summary.files_written, 2);
        assert_eq!(summary.bytes_written, 6);
        for name in ["database.tdb", "database.tdb.vec"] {
            assert_eq!(fs::read(target.join(name)).unwrap(), b"new");
        }
        assert!(!target.join("database.tdb.text").exists());
        assert_eq!(fs::read(other.join("database.tdb")).unwrap(), b"keep");
        assert_no_overlay_temp_files(target.parent().unwrap());
    }

    #[test]
    fn cancelling_database_staging_keeps_the_previous_file_group_intact() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let normalized_root = temp.path().join("normalized");
        let data_root = temp.path().join("data");
        let relative = "_tauritavern/databases/db-memory";
        let source = normalized_root.join(relative);
        let target = data_root.join(relative);
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        for name in ["database.tdb", "database.tdb.vec"] {
            fs::write(source.join(name), b"new").unwrap();
            fs::write(target.join(name), b"old").unwrap();
        }
        fs::write(target.join("database.tdb.text"), b"keep index").unwrap();
        let cancelled = AtomicBool::new(false);
        let failure = apply_overlay(
            &normalized_root,
            &data_root,
            6,
            &mut |_, _, _| cancelled.store(true, Ordering::SeqCst),
            &|| cancelled.load(Ordering::SeqCst),
        )
        .unwrap_err();

        assert!(matches!(failure.error, DomainError::Cancelled(_)));
        assert!(!failure.local_applied.changed());
        for name in ["database.tdb", "database.tdb.vec"] {
            assert_eq!(fs::read(target.join(name)).unwrap(), b"old");
        }
        assert_eq!(
            fs::read(target.join("database.tdb.text")).unwrap(),
            b"keep index"
        );
        assert_no_overlay_temp_files(target.parent().unwrap());
    }

    #[test]
    fn apply_overlay_preserves_existing_file_when_cancelled_after_same_volume_move() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let normalized_root = temp.path().join("normalized");
        let data_root = temp.path().join("data");
        std::fs::create_dir_all(&normalized_root).expect("create normalized root");
        std::fs::create_dir_all(&data_root).expect("create data root");
        std::fs::write(normalized_root.join("settings.json"), b"new")
            .expect("write normalized file");
        std::fs::write(data_root.join("settings.json"), b"old").expect("write target file");

        let checks = AtomicUsize::new(0);
        let is_cancelled = || checks.fetch_add(1, Ordering::SeqCst) >= 1;
        let mut progress = |_stage: &str, _percent: f32, _message: &str| {};

        let failure = apply_overlay(
            &normalized_root,
            &data_root,
            3,
            &mut progress,
            &is_cancelled,
        )
        .expect_err("cancelled apply should fail");

        assert!(matches!(failure.error, DomainError::Cancelled(_)));
        assert!(!failure.local_applied.changed());
        assert_eq!(
            std::fs::read(data_root.join("settings.json")).expect("read target file"),
            b"old"
        );
        assert_no_overlay_temp_files(&data_root);
    }

    #[test]
    fn apply_overlay_preserves_directory_when_cancelled_after_same_volume_move() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let normalized_root = temp.path().join("normalized");
        let data_root = temp.path().join("data");
        let target_path = data_root.join("settings.json");
        std::fs::create_dir_all(&normalized_root).expect("create normalized root");
        std::fs::create_dir_all(target_path.join("child")).expect("create target directory");
        std::fs::write(normalized_root.join("settings.json"), b"new")
            .expect("write normalized file");
        std::fs::write(target_path.join("child/old.txt"), b"old").expect("write target child");

        let checks = AtomicUsize::new(0);
        let is_cancelled = || checks.fetch_add(1, Ordering::SeqCst) >= 1;
        let mut progress = |_stage: &str, _percent: f32, _message: &str| {};

        let failure = apply_overlay(
            &normalized_root,
            &data_root,
            3,
            &mut progress,
            &is_cancelled,
        )
        .expect_err("cancelled apply should fail");

        assert!(matches!(failure.error, DomainError::Cancelled(_)));
        assert!(!failure.local_applied.changed());
        assert!(target_path.is_dir());
        assert_eq!(
            std::fs::read(target_path.join("child/old.txt")).expect("read target child"),
            b"old"
        );
        assert_no_overlay_temp_files(&data_root);
    }

    #[test]
    fn apply_overlay_replaces_directory_with_file_by_same_volume_move() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let normalized_root = temp.path().join("normalized");
        let data_root = temp.path().join("data");
        let target_path = data_root.join("settings.json");
        std::fs::create_dir_all(&normalized_root).expect("create normalized root");
        std::fs::create_dir_all(target_path.join("child")).expect("create target directory");
        std::fs::write(normalized_root.join("settings.json"), b"new")
            .expect("write normalized file");
        std::fs::write(target_path.join("child/old.txt"), b"old").expect("write target child");

        let mut reports = Vec::new();
        let mut report_progress = |stage: &str, percent: f32, _message: &str| {
            if stage == "applying" {
                reports.push(percent);
            }
        };
        let summary = apply_overlay(
            &normalized_root,
            &data_root,
            3,
            &mut report_progress,
            &|| false,
        )
        .expect("apply overlay");

        assert!(summary.changed());
        assert_eq!(summary.files_written, 1);
        assert_eq!(summary.bytes_written, 3);
        assert_eq!(
            std::fs::read(&target_path).expect("read target file"),
            b"new"
        );
        assert!(!normalized_root.join("settings.json").exists());
        assert_eq!(reports.last().copied(), Some(99.0));
    }

    #[test]
    fn apply_overlay_does_not_report_mutation_for_existing_directory_only_overlay() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let normalized_root = temp.path().join("normalized");
        let data_root = temp.path().join("data");
        std::fs::create_dir_all(normalized_root.join("characters"))
            .expect("create normalized directory");
        std::fs::create_dir_all(data_root.join("characters")).expect("create target directory");

        let mut progress = |_stage: &str, _percent: f32, _message: &str| {};
        let summary = apply_overlay(&normalized_root, &data_root, 0, &mut progress, &|| false)
            .expect("apply overlay");

        assert!(!summary.changed());
    }

    #[test]
    fn publish_sqlite_with_rollback_propagates_restore_reopen_failure_details() {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_root = temp.path().join("data");
        let private_root = data_root.join("_tauritavern");
        std::fs::create_dir_all(&private_root).unwrap();
        let live_db = private_root.join("library.db");
        std::fs::write(&live_db, b"original-db-bytes").unwrap();

        let staged = temp.path().join("staged.db");
        std::fs::write(&staged, b"candidate-db-bytes").unwrap();

        let closed = std::sync::Arc::new(AtomicBool::new(false));
        let reopen_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let quarantined = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let cl = std::sync::Arc::clone(&closed);
        let rc = std::sync::Arc::clone(&reopen_calls);
        let q = std::sync::Arc::clone(&quarantined);
        let finalize = move |_: &Path, phase: ImportedStoragePhase<'_>| match phase {
            ImportedStoragePhase::PrepareOverlay { .. } => Ok(()),
            ImportedStoragePhase::ReopenAndVerify => {
                let n = rc.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err(DomainError::InvalidData("candidate corrupt".into()))
                } else {
                    Err(DomainError::InternalError("reopen previous failed".into()))
                }
            }
            ImportedStoragePhase::CloseForRollback => {
                cl.store(true, Ordering::SeqCst);
                Ok(())
            }
            ImportedStoragePhase::QuarantineWrites(reason) => {
                *q.lock().unwrap() = Some(reason.to_string());
                Ok(())
            }
        };

        let mut progress = |_s: &str, _p: f32, _m: &str| {};
        let mut local_applied = DataArchiveLocalMutationSummary::default();
        let mut swap_started = false;
        let err = publish_sqlite_with_rollback(
            &staged,
            &data_root,
            &mut progress,
            &|| false,
            &mut local_applied,
            Some(&finalize),
            &mut swap_started,
        )
        .expect_err("must propagate reopen error");
        let msg = err.to_string();
        assert!(swap_started);
        assert!(closed.load(Ordering::SeqCst));
        assert!(msg.contains("candidate corrupt"), "got: {msg}");
        assert!(msg.contains("reopen previous failed"), "got: {msg}");
        assert!(quarantined.lock().unwrap().is_some());
        assert_eq!(std::fs::read(&live_db).unwrap(), b"original-db-bytes");
        assert!(!private_root.join(SQLITE_IMPORT_STATE_FILE).exists());
    }

    #[test]
    fn publish_sqlite_marker_clear_failure_rolls_back_when_retry_clears_or_quarantines_when_stuck()
    {
        // Case 1: Transient marker-delete failure on commit -> closes candidate, restores previous DB,
        // clears marker on rollback, and reopens previous DB cleanly (no quarantine).
        {
            let temp = tempfile::tempdir().expect("tempdir");
            let data_root = temp.path().join("data");
            let private_root = data_root.join("_tauritavern");
            std::fs::create_dir_all(&private_root).unwrap();
            let live_db = private_root.join("library.db");
            std::fs::write(&live_db, b"original-db").unwrap();
            let staged = temp.path().join("staged.db");
            std::fs::write(&staged, b"candidate-db").unwrap();

            let closed = std::sync::Arc::new(AtomicBool::new(false));
            let reopened = std::sync::Arc::new(AtomicUsize::new(0));
            let quarantined = std::sync::Arc::new(AtomicBool::new(false));
            let cl = std::sync::Arc::clone(&closed);
            let ro = std::sync::Arc::clone(&reopened);
            let q = std::sync::Arc::clone(&quarantined);
            let finalize = move |_: &Path, phase: ImportedStoragePhase<'_>| match phase {
                ImportedStoragePhase::PrepareOverlay { .. } => Ok(()),
                ImportedStoragePhase::ReopenAndVerify => {
                    ro.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
                ImportedStoragePhase::CloseForRollback => {
                    cl.store(true, Ordering::SeqCst);
                    Ok(())
                }
                ImportedStoragePhase::QuarantineWrites(_) => {
                    q.store(true, Ordering::SeqCst);
                    Ok(())
                }
            };
            let rm_attempts = AtomicUsize::new(0);
            let remove_state = |p: &Path| {
                if rm_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "transient lock",
                    ))
                } else {
                    fs::remove_file(p)
                }
            };

            let mut progress = |_s: &str, _p: f32, _m: &str| {};
            let mut local_applied = DataArchiveLocalMutationSummary::default();
            let mut swap_started = false;
            let err = publish_sqlite_with_rollback_impl(
                &staged,
                &data_root,
                &mut progress,
                &|| false,
                &mut local_applied,
                Some(&finalize),
                &mut swap_started,
                &remove_state,
            )
            .expect_err("commit marker clear failure must fail publish");
            assert!(err.to_string().contains("transient lock"));
            assert!(closed.load(Ordering::SeqCst));
            assert_eq!(reopened.load(Ordering::SeqCst), 2);
            assert!(!quarantined.load(Ordering::SeqCst));
            assert_eq!(std::fs::read(&live_db).unwrap(), b"original-db");
            assert!(!private_root.join(SQLITE_IMPORT_STATE_FILE).exists());
        }

        // Case 2: Persistent marker-delete failure -> does NOT reopen candidate or previous DB,
        // enters write-quarantine, and reports all recovery artifact paths.
        {
            let temp = tempfile::tempdir().expect("tempdir");
            let data_root = temp.path().join("data");
            let private_root = data_root.join("_tauritavern");
            std::fs::create_dir_all(&private_root).unwrap();
            let live_db = private_root.join("library.db");
            std::fs::write(&live_db, b"original-db").unwrap();
            let staged = temp.path().join("staged.db");
            std::fs::write(&staged, b"candidate-db").unwrap();

            let reopened = std::sync::Arc::new(AtomicUsize::new(0));
            let quarantined = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
            let ro = std::sync::Arc::clone(&reopened);
            let q = std::sync::Arc::clone(&quarantined);
            let finalize = move |_: &Path, phase: ImportedStoragePhase<'_>| match phase {
                ImportedStoragePhase::PrepareOverlay { .. } => Ok(()),
                ImportedStoragePhase::ReopenAndVerify => {
                    ro.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
                ImportedStoragePhase::CloseForRollback => Ok(()),
                ImportedStoragePhase::QuarantineWrites(reason) => {
                    *q.lock().unwrap() = Some(reason.to_string());
                    Ok(())
                }
            };
            let remove_state = |_: &Path| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "stuck state marker",
                ))
            };

            let mut progress = |_s: &str, _p: f32, _m: &str| {};
            let mut local_applied = DataArchiveLocalMutationSummary::default();
            let mut swap_started = false;
            let err = publish_sqlite_with_rollback_impl(
                &staged,
                &data_root,
                &mut progress,
                &|| false,
                &mut local_applied,
                Some(&finalize),
                &mut swap_started,
                &remove_state,
            )
            .expect_err("persistent marker failure must fail and quarantine");
            let msg = err.to_string();
            assert!(msg.contains(SQLITE_IMPORT_STATE_FILE), "got: {msg}");
            assert!(msg.contains(SQLITE_IMPORT_PREVIOUS_FILE), "got: {msg}");
            assert!(msg.contains("library.db"), "got: {msg}");
            // Must NOT reopen a writable handle while the state marker remains stuck.
            assert_eq!(reopened.load(Ordering::SeqCst), 1);
            assert!(quarantined.lock().unwrap().is_some());
            assert!(private_root.join(SQLITE_IMPORT_STATE_FILE).exists());
            assert_eq!(std::fs::read(&live_db).unwrap(), b"original-db");
        }
    }

    #[test]
    fn apply_overlay_rejects_pending_local_or_staged_recovery_artifacts_before_mutating_target() {
        // 1. Target has pending local recovery artifacts -> reject before touching default-user/.
        {
            let temp = tempfile::tempdir().unwrap();
            let normalized = temp.path().join("normalized");
            let data_root = temp.path().join("data");
            std::fs::create_dir_all(normalized.join("default-user")).unwrap();
            std::fs::write(normalized.join("default-user/note.txt"), b"incoming").unwrap();
            std::fs::create_dir_all(data_root.join("_tauritavern")).unwrap();
            std::fs::write(
                data_root
                    .join("_tauritavern")
                    .join(SQLITE_IMPORT_STATE_FILE),
                br#"{"phase":"verifying","had_previous":true}"#,
            )
            .unwrap();
            std::fs::write(
                data_root
                    .join("_tauritavern")
                    .join(SQLITE_IMPORT_PREVIOUS_FILE),
                b"real-local-prev",
            )
            .unwrap();

            let mut progress = |_s: &str, _p: f32, _m: &str| {};
            let failure = apply_overlay(&normalized, &data_root, 8, &mut progress, &|| false)
                .expect_err("must reject overlay while local recovery artifacts exist");
            assert!(!failure.local_applied.changed());
            assert!(!data_root.join("default-user/note.txt").exists());
            assert_eq!(
                std::fs::read(
                    data_root
                        .join("_tauritavern")
                        .join(SQLITE_IMPORT_PREVIOUS_FILE)
                )
                .unwrap(),
                b"real-local-prev"
            );
        }

        // 2. Normalized overlay contains a forbidden recovery artifact -> reject before mutation.
        {
            let temp = tempfile::tempdir().unwrap();
            let normalized = temp.path().join("normalized");
            let data_root = temp.path().join("data");
            std::fs::create_dir_all(normalized.join("_tauritavern")).unwrap();
            std::fs::create_dir_all(normalized.join("default-user")).unwrap();
            std::fs::write(normalized.join("default-user/note.txt"), b"incoming").unwrap();
            std::fs::write(
                normalized
                    .join("_tauritavern")
                    .join(SQLITE_IMPORT_PREVIOUS_FILE),
                b"foreign-prev",
            )
            .unwrap();

            let mut progress = |_s: &str, _p: f32, _m: &str| {};
            let failure = apply_overlay(&normalized, &data_root, 8, &mut progress, &|| false)
                .expect_err("must reject forbidden staged recovery artifact");
            assert!(matches!(failure.error, DomainError::InvalidData(_)));
            assert!(!failure.local_applied.changed());
            assert!(!data_root.join("default-user/note.txt").exists());
        }
    }

    #[test]
    fn apply_overlay_skips_archive_sqlite_sidecars_and_publish_purges_target_sidecars_before_reopen()
     {
        let temp = tempfile::tempdir().expect("create temp dir");
        let normalized_root = temp.path().join("normalized");
        let data_root = temp.path().join("data");
        let staged_private = normalized_root.join("_tauritavern");
        let target_private = data_root.join("_tauritavern");
        fs::create_dir_all(&staged_private).unwrap();
        fs::create_dir_all(&target_private).unwrap();

        fs::write(staged_private.join("library.db"), b"archive-db-deferred").unwrap();
        fs::write(staged_private.join("library.db-wal"), b"archive-stale-wal").unwrap();
        fs::write(staged_private.join("library.db-shm"), b"archive-stale-shm").unwrap();
        fs::write(
            staged_private.join("library.db-journal"),
            b"archive-stale-journal",
        )
        .unwrap();
        fs::write(staged_private.join("marker.txt"), b"overlay-ok").unwrap();
        fs::write(target_private.join("library.db"), b"previous-db").unwrap();

        let mut progress = |_stage: &str, _percent: f32, _message: &str| {};
        let summary = apply_overlay(&normalized_root, &data_root, 10, &mut progress, &|| false)
            .expect("apply overlay should succeed");

        assert!(summary.changed());
        assert_eq!(
            fs::read(target_private.join("marker.txt")).unwrap(),
            b"overlay-ok"
        );
        assert_eq!(
            fs::read(target_private.join("library.db")).unwrap(),
            b"previous-db",
            "apply_overlay must defer library.db to publish_sqlite_with_rollback"
        );
        for sidecar in ["library.db-wal", "library.db-shm", "library.db-journal"] {
            assert!(
                !target_private.join(sidecar).exists(),
                "archive sidecar {sidecar} must never be copied into target"
            );
        }

        // Seed stale sidecar files in target `_tauritavern/` before publishing the new DB.
        for sidecar in ["library.db-wal", "library.db-shm", "library.db-journal"] {
            fs::write(target_private.join(sidecar), b"pre-existing-stale-frames").unwrap();
        }

        let staged_db = temp.path().join("staged-library.db");
        fs::write(&staged_db, b"fresh-published-db").unwrap();

        let verified_clean_at_reopen = std::sync::Arc::new(AtomicBool::new(false));
        let verified_flag = std::sync::Arc::clone(&verified_clean_at_reopen);
        let finalize = move |root: &Path, phase: ImportedStoragePhase<'_>| match phase {
            ImportedStoragePhase::ReopenAndVerify => {
                let private = root.join("_tauritavern");
                assert_eq!(
                    fs::read(private.join("library.db")).unwrap(),
                    b"fresh-published-db"
                );
                for sidecar in ["library.db-wal", "library.db-shm", "library.db-journal"] {
                    assert!(
                        !private.join(sidecar).exists(),
                        "pre-existing {sidecar} must be purged before ReopenAndVerify"
                    );
                }
                verified_flag.store(true, Ordering::SeqCst);
                Ok(())
            }
            _ => Ok(()),
        };

        let mut local_applied = DataArchiveLocalMutationSummary::default();
        let mut swap_started = false;
        publish_sqlite_with_rollback(
            &staged_db,
            &data_root,
            &mut progress,
            &|| false,
            &mut local_applied,
            Some(&finalize),
            &mut swap_started,
        )
        .expect("publish should succeed");

        assert!(swap_started);
        assert!(verified_clean_at_reopen.load(Ordering::SeqCst));
        assert_eq!(
            fs::read(target_private.join("library.db")).unwrap(),
            b"fresh-published-db"
        );
        for artifact in [
            "library.db-wal",
            "library.db-shm",
            "library.db-journal",
            SQLITE_IMPORT_PREVIOUS_FILE,
            SQLITE_IMPORT_CANDIDATE_FILE,
            SQLITE_IMPORT_STATE_FILE,
        ] {
            assert!(
                !target_private.join(artifact).exists(),
                "artifact {artifact} should not remain after clean publish"
            );
        }
    }

    #[test]
    fn publish_sqlite_first_publish_verification_failure_cleans_up_without_second_reopen() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let data_root = temp.path().join("data");
        let private_root = data_root.join("_tauritavern");
        fs::create_dir_all(&private_root).unwrap();
        assert!(!private_root.join("library.db").exists());

        let staged_db = temp.path().join("staged-first.db");
        fs::write(&staged_db, b"unverified-first-db").unwrap();

        let reopen_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let close_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let quarantine_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let rc = std::sync::Arc::clone(&reopen_calls);
        let cc = std::sync::Arc::clone(&close_calls);
        let qc = std::sync::Arc::clone(&quarantine_calls);

        let finalize = move |root: &Path, phase: ImportedStoragePhase<'_>| match phase {
            ImportedStoragePhase::ReopenAndVerify => {
                rc.fetch_add(1, Ordering::SeqCst);
                let private = root.join("_tauritavern");
                // Simulate SQLite creating sidecars while opening the candidate before failing verification.
                fs::write(private.join("library.db-wal"), b"candidate-wal").unwrap();
                fs::write(private.join("library.db-shm"), b"candidate-shm").unwrap();
                fs::write(private.join("library.db-journal"), b"candidate-journal").unwrap();
                Err(DomainError::InvalidData(
                    "first publish integrity check failed".into(),
                ))
            }
            ImportedStoragePhase::CloseForRollback => {
                cc.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            ImportedStoragePhase::QuarantineWrites(_) => {
                qc.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            ImportedStoragePhase::PrepareOverlay { .. } => Ok(()),
        };

        let mut progress = |_stage: &str, _percent: f32, _message: &str| {};
        let mut local_applied = DataArchiveLocalMutationSummary::default();
        let mut swap_started = false;
        let err = publish_sqlite_with_rollback(
            &staged_db,
            &data_root,
            &mut progress,
            &|| false,
            &mut local_applied,
            Some(&finalize),
            &mut swap_started,
        )
        .expect_err("first-publish verification failure must propagate");

        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(
            err.to_string()
                .contains("first publish integrity check failed")
        );
        assert!(swap_started);
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            reopen_calls.load(Ordering::SeqCst),
            1,
            "had_previous == false must not invoke ReopenAndVerify a second time"
        );
        assert_eq!(quarantine_calls.load(Ordering::SeqCst), 0);

        for leftover in [
            "library.db",
            "library.db-wal",
            "library.db-shm",
            "library.db-journal",
            SQLITE_IMPORT_STATE_FILE,
            SQLITE_IMPORT_PREVIOUS_FILE,
            SQLITE_IMPORT_CANDIDATE_FILE,
        ] {
            assert!(
                !private_root.join(leftover).exists(),
                "unverified first-publish artifact {leftover} must be cleaned up"
            );
        }
    }

    #[test]
    fn copy_file_to_temp_midway_cancel_cleans_up_tmp_leftover() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let source_path = temp.path().join("source.bin");
        let target_path = temp.path().join("target.bin");
        let payload = vec![b'k'; 1024];
        fs::write(&source_path, &payload).unwrap();

        let temp_path = overlay_temp_path(&target_path);
        let mut copy_buffer = vec![0u8; 64];
        let mut byte_progress = ByteProgress::new(payload.len() as u64, 92.0, 99.0);
        let mut report_progress = |_stage: &str, _percent: f32, _message: &str| {};

        let checks = AtomicUsize::new(0);
        let saw_partial_temp = AtomicBool::new(false);
        let temp_path_check = temp_path.clone();
        let is_cancelled = || {
            let step = checks.fetch_add(1, Ordering::SeqCst);
            if step == 2 {
                if temp_path_check.is_file() {
                    saw_partial_temp.store(true, Ordering::SeqCst);
                }
                true
            } else {
                step > 2
            }
        };

        let err = copy_file_to_temp(
            &source_path,
            &temp_path,
            &mut copy_buffer,
            &mut byte_progress,
            &mut report_progress,
            &is_cancelled,
        )
        .expect_err("mid-way cancel must abort cross-device fallback copy");

        assert!(matches!(err, DomainError::Cancelled(_)));
        assert!(
            saw_partial_temp.load(Ordering::SeqCst),
            "cancellation must occur after partial bytes were written to temp file"
        );
        assert!(!temp_path.exists());
        assert_no_overlay_temp_files(temp.path());
        assert_eq!(fs::read(&source_path).unwrap(), payload);
    }

    #[test]
    fn apply_overlay_replaces_regular_file_with_directory() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let normalized_root = temp.path().join("normalized");
        let data_root = temp.path().join("data");
        fs::create_dir_all(normalized_root.join("characters")).unwrap();
        fs::create_dir_all(normalized_root.join("empty_slot")).unwrap();
        fs::create_dir_all(&data_root).unwrap();

        let payload = br#"{"name":"Hero"}"#;
        fs::write(normalized_root.join("characters/hero.json"), payload).unwrap();
        fs::write(data_root.join("characters"), b"blocking-regular-file").unwrap();
        fs::write(data_root.join("empty_slot"), b"blocking-empty-slot").unwrap();

        let mut progress = |_stage: &str, _percent: f32, _message: &str| {};
        let summary = apply_overlay(
            &normalized_root,
            &data_root,
            payload.len() as u64,
            &mut progress,
            &|| false,
        )
        .expect("regular file should be replaced by directory during apply");

        assert!(summary.changed());
        assert_eq!(summary.files_written, 1);
        assert_eq!(summary.bytes_written, payload.len() as u64);
        assert!(data_root.join("characters").is_dir());
        assert_eq!(
            fs::read(data_root.join("characters/hero.json")).unwrap(),
            payload
        );
        assert!(data_root.join("empty_slot").is_dir());
        assert_no_overlay_temp_files(&data_root);
        assert_no_overlay_temp_files(&data_root.join("characters"));
    }
}
