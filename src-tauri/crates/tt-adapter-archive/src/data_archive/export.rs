use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Seek, Write};
use std::path::Path;
use zip::write::SimpleFileOptions as FileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::zipkit::export_file_options;
use tt_contracts::settings::{CORE_FILE, USER_SETTINGS_FILES};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::{Personas, insert_personas};
use tt_domain::models::settings::repair::repair_prompt_manager_settings;
use tt_ports::data_archive::StructuredExportSink;

const STRUCTURED_STREAM_CHUNK_BYTES: usize = 64 * 1024;

pub(crate) type StructuredExportStream<'a> =
    &'a mut dyn FnMut(&mut dyn StructuredExportSink) -> Result<(), DomainError>;

/// All 8 SillyTavern / `ttsync-core 2.6.0` preset directories owned by SQLite `presets`
/// (2 active Chat Completion / Reasoning buckets + 6 retired Text Completion buckets).
const SQLITE_OWNED_PRESET_DIRS: [&str; 8] = [
    "OpenAI Settings",
    "reasoning",
    "KoboldAI Settings",
    "NovelAI Settings",
    "TextGen Settings",
    "instruct",
    "context",
    "sysprompt",
];

type ReadPersonas = fn(&Path) -> Result<Personas, DomainError>;

use super::DataArchiveExportResult;
use super::shared::{
    ByteProgress, COPY_BUFFER_BYTES, FILE_IO_BUFFER_BYTES, copy_stream_with_cancel,
    ensure_not_cancelled, internal_error, normalize_archive_entry_path, path_components,
    read_directory_sorted,
};

pub(crate) fn run_export_data_archive(
    data_root: &Path,
    output_path: &Path,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    read_personas: ReadPersonas,
) -> Result<DataArchiveExportResult, DomainError> {
    run_export_archive(
        data_root,
        output_path,
        "data",
        &|relative_path| !is_transient_entry(relative_path),
        None,
        report_progress,
        is_cancelled,
        read_personas,
    )
}

pub(crate) fn run_export_user_backup_archive(
    user_root: &Path,
    output_path: &Path,
    include_secrets: bool,
    stream_structured: Option<StructuredExportStream<'_>>,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    read_personas: ReadPersonas,
) -> Result<DataArchiveExportResult, DomainError> {
    let sqlite_authoritative = stream_structured.is_some();
    run_export_archive(
        user_root,
        output_path,
        "",
        &|relative_path| {
            should_include_user_backup_entry(relative_path, include_secrets, sqlite_authoritative)
        },
        stream_structured,
        report_progress,
        is_cancelled,
        read_personas,
    )
}

struct CancellableZipEntryWriter<'a, W: Write + Seek> {
    writer: &'a mut ZipWriter<W>,
    progress: &'a mut ByteProgress,
    report_progress: &'a mut dyn FnMut(&str, f32, &str),
    is_cancelled: &'a dyn Fn() -> bool,
    bytes_since_cancel_check: usize,
    sink_error: Option<DomainError>,
}

impl<W: Write + Seek> Write for CancellableZipEntryWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.bytes_since_cancel_check >= STRUCTURED_STREAM_CHUNK_BYTES {
            if (self.is_cancelled)() {
                self.sink_error = Some(DomainError::cancelled("Job cancelled"));
                // Use ErrorKind::Other rather than Interrupted because `write_all`/`io::copy`
                // retry Interrupted indefinitely.
                return Err(std::io::Error::other("Job cancelled"));
            }
            self.bytes_since_cancel_check = 0;
        }
        let remaining_before_check = STRUCTURED_STREAM_CHUNK_BYTES - self.bytes_since_cancel_check;
        let to_write = buf.len().min(remaining_before_check);
        match self.writer.write(&buf[..to_write]) {
            Ok(written) => {
                self.bytes_since_cancel_check =
                    self.bytes_since_cancel_check.saturating_add(written);
                self.progress.advance(
                    written as u64,
                    "zipping",
                    "Writing archive data",
                    self.report_progress,
                );
                Ok(written)
            }
            Err(error) => {
                if error.kind() != std::io::ErrorKind::Interrupted {
                    self.sink_error = Some(internal_error(
                        "Failed to write structured file to archive",
                        &error,
                    ));
                }
                Err(error)
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush().inspect_err(|error| {
            if error.kind() != std::io::ErrorKind::Interrupted {
                self.sink_error = Some(internal_error(
                    "Failed to flush structured file to archive",
                    error,
                ));
            }
        })
    }
}

struct ZipStructuredExportSink<'a, W: Write + Seek> {
    writer: &'a mut ZipWriter<W>,
    archive_root_prefix: &'a str,
    dir_options: FileOptions,
    emitted_dirs: &'a mut HashSet<String>,
    structured_paths: &'a mut HashSet<String>,
    fs_bytes: u64,
    estimated_structured_bytes: u64,
    progress: &'a mut Option<ByteProgress>,
    report_progress: &'a mut dyn FnMut(&str, f32, &str),
    is_cancelled: &'a dyn Fn() -> bool,
}

impl<W: Write + Seek> StructuredExportSink for ZipStructuredExportSink<'_, W> {
    fn ensure_not_cancelled(&self) -> Result<(), DomainError> {
        ensure_not_cancelled(self.is_cancelled)
    }

    fn add_estimated_bytes(&mut self, bytes: u64) {
        self.estimated_structured_bytes = self.estimated_structured_bytes.saturating_add(bytes);
    }

    fn write_entry_with(
        &mut self,
        rel_path: &str,
        write_body: &mut dyn FnMut(&mut dyn Write) -> Result<(), DomainError>,
    ) -> Result<(), DomainError> {
        ensure_not_cancelled(self.is_cancelled)?;
        let clean_rel = rel_path.trim_start_matches('/');
        if let Some((parent, _)) = clean_rel.rsplit_once('/') {
            let mut prefix = String::new();
            for segment in parent.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(segment);
                let dir_entry = archive_entry_path(self.archive_root_prefix, &prefix);
                if self.emitted_dirs.insert(dir_entry.clone()) {
                    self.writer
                        .add_directory(format!("{dir_entry}/"), self.dir_options)
                        .map_err(|error| {
                            internal_error("Failed to add structured directory to archive", error)
                        })?;
                }
            }
        }
        let entry_path = archive_entry_path(self.archive_root_prefix, clean_rel);
        let file_options = export_file_options(Path::new(clean_rel));
        self.writer
            .start_file(&entry_path, file_options)
            .map_err(|error| internal_error("Failed to add structured file to archive", error))?;
        self.structured_paths.insert(clean_rel.to_owned());

        let progress = self.progress.get_or_insert_with(|| {
            ByteProgress::new(
                self.fs_bytes
                    .saturating_add(self.estimated_structured_bytes),
                3.0,
                96.0,
            )
        });
        let mut entry_writer = CancellableZipEntryWriter {
            writer: self.writer,
            progress,
            report_progress: self.report_progress,
            is_cancelled: self.is_cancelled,
            bytes_since_cancel_check: 0,
            sink_error: None,
        };
        let body_result = write_body(&mut entry_writer);
        if let Some(sink_error) = entry_writer.sink_error.take() {
            return Err(sink_error);
        }
        body_result?;
        ensure_not_cancelled(self.is_cancelled)?;
        Ok(())
    }
}

struct PartialArchiveFileGuard<'a> {
    path: &'a Path,
    armed: bool,
}

impl<'a> PartialArchiveFileGuard<'a> {
    fn create_new(path: &'a Path) -> Result<(Self, File), DomainError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| internal_error("Failed to create export archive file", error))?;
        Ok((Self { path, armed: true }, file))
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartialArchiveFileGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(remove_error) = fs::remove_file(self.path)
            && remove_error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %self.path.display(),
                error = %remove_error,
                "Failed to remove incomplete export archive after failure"
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_export_archive(
    source_root: &Path,
    output_path: &Path,
    archive_root_prefix: &str,
    include_entry: &dyn Fn(&Path) -> bool,
    stream_structured: Option<StructuredExportStream<'_>>,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    read_personas: ReadPersonas,
) -> Result<DataArchiveExportResult, DomainError> {
    report_progress("preparing", 0.0, "Preparing export");
    ensure_not_cancelled(is_cancelled)?;

    if !source_root.is_dir() {
        return Err(DomainError::NotFound(format!(
            "Export source directory not found: {}",
            source_root.display()
        )));
    }

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| internal_error("Failed to create export output directory", error))?;
    }

    let normalized_archive_root_prefix = archive_root_prefix.trim_matches('/');
    let fs_bytes = total_export_bytes(source_root, source_root, include_entry, is_cancelled)?;
    report_progress("zipping", 3.0, "Writing archive data");

    let dir_options = FileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o755);

    // Bind `partial_file_guard` before `output_file` so the OS file handle always drops and closes
    // before `PartialArchiveFileGuard::drop` unlinks `output_path` (including on Windows and on
    // panic unwinding). The guard is only constructed once `create_new(true)` succeeds, so a
    // pre-existing file at `output_path` is never deleted on collision.
    let (mut partial_file_guard, output_file) = PartialArchiveFileGuard::create_new(output_path)?;

    {
        let buffered_output = BufWriter::with_capacity(FILE_IO_BUFFER_BYTES, output_file);
        let mut writer = ZipWriter::new(buffered_output);

        if !normalized_archive_root_prefix.is_empty() {
            writer
                .add_directory(format!("{}/", normalized_archive_root_prefix), dir_options)
                .map_err(|error| internal_error("Failed to add archive root directory", error))?;
        }

        let mut emitted_dirs = HashSet::<String>::new();
        let mut structured_paths = HashSet::<String>::new();
        let mut progress = None;

        // Stream SQLite-backed structured files first (SillyTavern user backup compat).
        if let Some(stream_structured) = stream_structured {
            let mut sink = ZipStructuredExportSink {
                writer: &mut writer,
                archive_root_prefix: normalized_archive_root_prefix,
                dir_options,
                emitted_dirs: &mut emitted_dirs,
                structured_paths: &mut structured_paths,
                fs_bytes,
                estimated_structured_bytes: 0,
                progress: &mut progress,
                report_progress,
                is_cancelled,
            };
            stream_structured(&mut sink)?;
        }

        let mut progress = progress.unwrap_or_else(|| ByteProgress::new(fs_bytes, 3.0, 96.0));
        let mut copy_buffer = vec![0u8; COPY_BUFFER_BYTES];
        write_export_entries(
            &mut writer,
            source_root,
            source_root,
            normalized_archive_root_prefix,
            include_entry,
            &structured_paths,
            &mut emitted_dirs,
            dir_options,
            &mut progress,
            &mut copy_buffer,
            report_progress,
            is_cancelled,
            read_personas,
        )?;
        progress.complete("zipping", "Archive data written", report_progress);

        let mut buffered_output = writer
            .finish()
            .map_err(|error| internal_error("Failed to finalize export archive", error))?;
        buffered_output
            .flush()
            .map_err(|error| internal_error("Failed to flush export archive", error))?;
    }

    ensure_not_cancelled(is_cancelled)?;
    partial_file_guard.disarm();

    report_progress("finalizing", 100.0, "Export completed");

    Ok(DataArchiveExportResult {
        archive_path: output_path.to_path_buf(),
    })
}

fn total_export_bytes(
    root: &Path,
    current: &Path,
    include_entry: &dyn Fn(&Path) -> bool,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<u64, DomainError> {
    let mut total_bytes = 0u64;

    for entry in read_directory_sorted(current)? {
        ensure_not_cancelled(is_cancelled)?;

        let file_type = entry
            .file_type()
            .map_err(|error| internal_error("Failed to read export entry type", error))?;
        let path = entry.path();
        let relative_path = path
            .strip_prefix(root)
            .map_err(|error| internal_error("Failed to resolve export relative path", error))?;
        if !include_entry(relative_path) {
            continue;
        }

        if file_type.is_dir() {
            total_bytes = total_bytes.saturating_add(total_export_bytes(
                root,
                &path,
                include_entry,
                is_cancelled,
            )?);
            continue;
        }

        if file_type.is_file() {
            let file_size = entry
                .metadata()
                .map_err(|error| internal_error("Failed to read export file metadata", error))?
                .len();
            total_bytes = total_bytes.saturating_add(file_size);
        }
    }

    Ok(total_bytes)
}

#[allow(clippy::too_many_arguments)]
fn write_export_entries(
    writer: &mut ZipWriter<impl Write + Seek>,
    root: &Path,
    current: &Path,
    archive_root_prefix: &str,
    include_entry: &dyn Fn(&Path) -> bool,
    emitted_files: &HashSet<String>,
    emitted_dirs: &mut HashSet<String>,
    dir_options: FileOptions,
    progress: &mut ByteProgress,
    copy_buffer: &mut [u8],
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    read_personas: ReadPersonas,
) -> Result<(), DomainError> {
    for entry in read_directory_sorted(current)? {
        ensure_not_cancelled(is_cancelled)?;

        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| internal_error("Failed to read export entry type", error))?;
        let relative_path = path
            .strip_prefix(root)
            .map_err(|error| internal_error("Failed to resolve export relative path", error))?;
        if !include_entry(relative_path) {
            continue;
        }

        let archive_relative_path = normalize_archive_entry_path(relative_path);
        let entry_path = archive_entry_path(archive_root_prefix, &archive_relative_path);

        if file_type.is_dir() {
            if emitted_dirs.insert(entry_path.clone()) {
                writer
                    .add_directory(format!("{}/", entry_path), dir_options)
                    .map_err(|error| internal_error("Failed to add directory to archive", error))?;
            }

            write_export_entries(
                writer,
                root,
                &path,
                archive_root_prefix,
                include_entry,
                emitted_files,
                emitted_dirs,
                dir_options,
                progress,
                copy_buffer,
                report_progress,
                is_cancelled,
                read_personas,
            )?;
            continue;
        }

        if !file_type.is_file() || emitted_files.contains(&archive_relative_path) {
            continue;
        }

        let file_options = export_file_options(&path);
        writer
            .start_file(&entry_path, file_options)
            .map_err(|error| internal_error("Failed to add file to archive", error))?;

        if matches!(
            archive_relative_path.as_str(),
            "settings.json" | "default-user/settings.json"
        ) {
            let source_bytes = write_export_settings(writer, &path, read_personas)?;
            progress.advance(
                source_bytes,
                "zipping",
                "Writing archive data",
                report_progress,
            );
            continue;
        }

        let mut source_file = File::open(&path)
            .map_err(|error| internal_error("Failed to open export source file", error))?;
        let mut on_bytes_copied = |bytes| {
            progress.advance(bytes, "zipping", "Writing archive data", report_progress);
        };
        copy_stream_with_cancel(
            &mut source_file,
            writer,
            copy_buffer,
            is_cancelled,
            &mut on_bytes_copied,
            "Failed to read export source file",
            "Failed to write file to archive",
        )?;
    }

    Ok(())
}

fn write_export_settings(
    writer: &mut impl Write,
    path: &Path,
    read_personas: ReadPersonas,
) -> Result<u64, DomainError> {
    let user_root = path.parent().expect("settings file parent");
    let mut settings = JsonDocument::default();
    let mut source_bytes = 0;
    for &name in USER_SETTINGS_FILES {
        let section_path = user_root.join(name);
        let bytes = match fs::read(&section_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && name != CORE_FILE => {
                continue;
            }
            Err(error) => {
                return Err(internal_error(
                    &format!("Failed to read {}", section_path.display()),
                    error,
                ));
            }
        };
        // Progress uses scanned source sizes; the section files are also archived.
        if name == CORE_FILE {
            source_bytes = bytes.len() as u64;
        }
        JsonDocument::parse(&bytes)
            .and_then(|section| settings.merge(section))
            .map_err(|error| {
                DomainError::InvalidData(format!(
                    "Invalid settings {}: {error}",
                    section_path.display()
                ))
            })?;
    }
    repair_prompt_manager_settings(&mut settings);
    insert_personas(&mut settings, &read_personas(user_root)?)?;
    writer
        .write_all(&settings.to_pretty_vec())
        .map_err(|error| internal_error("Failed to write settings to archive", error))?;
    Ok(source_bytes)
}

fn archive_entry_path(archive_root_prefix: &str, archive_relative_path: &str) -> String {
    if archive_root_prefix.is_empty() {
        return archive_relative_path.to_string();
    }

    format!("{}/{}", archive_root_prefix, archive_relative_path)
}

fn should_include_user_backup_entry(
    relative_path: &Path,
    include_secrets: bool,
    sqlite_authoritative: bool,
) -> bool {
    if is_transient_entry(relative_path) {
        return false;
    }

    if sqlite_authoritative
        && (is_sqlite_owned_preset_json_entry(relative_path)
            || is_sqlite_owned_character_png_entry(relative_path))
    {
        return false;
    }

    if include_secrets {
        return true;
    }

    let components = path_components(relative_path);
    match components.as_slice() {
        [file_name] => file_name != "secrets.json",
        [directory, file_name] if directory == "backups" => {
            !(file_name.starts_with("secrets_migration_") && file_name.ends_with(".json"))
        }
        _ => true,
    }
}

fn is_sqlite_owned_preset_json_entry(relative_path: &Path) -> bool {
    let components = path_components(relative_path);
    match components.as_slice() {
        [directory, file_name] => {
            let lower_file = file_name.to_ascii_lowercase();
            let is_standard_preset = SQLITE_OWNED_PRESET_DIRS.contains(&directory.as_str())
                && lower_file.ends_with(".json");
            let is_moving_ui_preset = directory == "movingUI" && lower_file.ends_with(".json");
            is_standard_preset || is_moving_ui_preset
        }
        _ => false,
    }
}

fn is_sqlite_owned_character_png_entry(relative_path: &Path) -> bool {
    let components = path_components(relative_path);
    match components.as_slice() {
        [directory, file_name] if directory == "characters" => {
            file_name.to_ascii_lowercase().ends_with(".png")
        }
        _ => false,
    }
}

fn is_chat_backup_staging_entry(relative_path: &Path) -> bool {
    const PREFIX: &str = ".tmp-chat-backup-";

    let components = path_components(relative_path);
    components.windows(2).any(|pair| {
        let [directory, file_name] = pair else {
            return false;
        };
        let Some(identifier) = file_name.strip_prefix(PREFIX) else {
            return false;
        };
        directory == "backups"
            && identifier.len() == 32
            && uuid::Uuid::parse_str(identifier).is_ok()
    })
}

fn is_document_staging_entry(relative_path: &Path) -> bool {
    let components = path_components(relative_path);
    matches!(
        components.as_slice(),
        [default_user, staging, ..]
            if default_user == "default-user" && staging == ".staging"
    ) || matches!(components.as_slice(), [staging, ..] if staging == ".staging")
}

fn is_sqlite_transient_or_backup_entry(relative_path: &Path) -> bool {
    let components = path_components(relative_path);
    match components.as_slice() {
        [private, entry, ..] if private == "_tauritavern" => {
            matches!(
                entry.as_str(),
                "library.db-wal"
                    | "library.db-shm"
                    | "library.db-journal"
                    | ".staging"
                    | tt_ports::database::SQLITE_CLEANUP_CLAIMS_DIR
            ) || entry.starts_with("legacy-flat-backup-")
                || tt_ports::database::is_sqlite_import_recovery_file(entry.as_str())
        }
        _ => false,
    }
}

fn is_transient_entry(relative_path: &Path) -> bool {
    is_chat_backup_staging_entry(relative_path)
        || is_document_staging_entry(relative_path)
        || is_sqlite_transient_or_backup_entry(relative_path)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn archives_exclude_staging_files_and_apply_the_user_backup_secrets_policy() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let data_root = temp.path().join("source");
        let user_root = data_root.join("default-user");
        fs::create_dir_all(user_root.join("backups")).unwrap();
        let staging = format!("backups/.tmp-chat-backup-{}", uuid::Uuid::nil().simple());
        let kept = "backups/.tmp-chat-backup-not-a-uuid";
        for path in [
            "secrets.json",
            "backups/secrets_migration_123.json",
            &staging,
            kept,
        ] {
            fs::write(user_root.join(path), b"{}").unwrap();
        }

        for (index, include_secrets) in [None, Some(false), Some(true)].into_iter().enumerate() {
            let output_path = temp.path().join(format!("export-{index}.zip"));
            let prefix = if let Some(include_secrets) = include_secrets {
                run_export_user_backup_archive(
                    &user_root,
                    &output_path,
                    include_secrets,
                    None,
                    &mut |_, _, _| {},
                    &|| false,
                    |_| Ok(Personas::new()),
                )
                .unwrap();
                ""
            } else {
                run_export_data_archive(
                    &data_root,
                    &output_path,
                    &mut |_, _, _| {},
                    &|| false,
                    |_| Ok(Personas::new()),
                )
                .unwrap();
                "data/default-user/"
            };
            let archive = zip::ZipArchive::new(File::open(output_path).unwrap()).unwrap();
            let names = archive
                .file_names()
                .map(|name| name.unwrap().into_owned())
                .collect::<Vec<_>>();
            for secret in ["secrets.json", "backups/secrets_migration_123.json"] {
                assert_eq!(
                    names.contains(&format!("{prefix}{secret}")),
                    include_secrets != Some(false)
                );
            }
            assert!(!names.contains(&format!("{prefix}{staging}")));
            assert!(names.contains(&format!("{prefix}{kept}")));
        }
    }

    #[test]
    fn full_data_export_excludes_sqlite_import_recovery_files() {
        use tt_ports::database::{
            SQLITE_CLEANUP_CLAIMS_DIR, SQLITE_IMPORT_CANDIDATE_FILE, SQLITE_IMPORT_PREVIOUS_FILE,
            SQLITE_IMPORT_STATE_FILE,
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let data_root = temp.path().join("source");
        let private_root = data_root.join("_tauritavern");
        fs::create_dir_all(private_root.join(SQLITE_CLEANUP_CLAIMS_DIR)).unwrap();
        fs::create_dir_all(data_root.join("default-user")).unwrap();
        fs::write(private_root.join("library.db"), b"live").unwrap();
        fs::write(private_root.join(SQLITE_IMPORT_STATE_FILE), b"{}").unwrap();
        fs::write(private_root.join(SQLITE_IMPORT_PREVIOUS_FILE), b"prev").unwrap();
        fs::write(private_root.join(SQLITE_IMPORT_CANDIDATE_FILE), b"cand").unwrap();
        fs::write(private_root.join("library.db.import-candidate-wal"), b"wal").unwrap();
        fs::write(
            private_root
                .join(SQLITE_CLEANUP_CLAIMS_DIR)
                .join("abc.claim"),
            b"claimed",
        )
        .unwrap();

        let output_path = temp.path().join("full.zip");
        run_export_data_archive(
            &data_root,
            &output_path,
            &mut |_, _, _| {},
            &|| false,
            |_| Ok(Personas::new()),
        )
        .expect("export full data");

        let archive = zip::ZipArchive::new(File::open(&output_path).unwrap()).unwrap();
        let names = archive
            .file_names()
            .map(|name| name.unwrap().into_owned())
            .collect::<Vec<_>>();
        assert!(names.contains(&"data/_tauritavern/library.db".to_string()));
        for forbidden in [
            SQLITE_IMPORT_STATE_FILE,
            SQLITE_IMPORT_PREVIOUS_FILE,
            SQLITE_IMPORT_CANDIDATE_FILE,
            "library.db.import-candidate-wal",
            "abc.claim",
        ] {
            assert!(
                !names.iter().any(|n| n.ends_with(forbidden)),
                "exported archive must exclude {forbidden}: {names:?}"
            );
        }
    }

    #[test]
    fn export_refuses_to_overwrite_existing_archive() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let source_root = temp.path().join("source");
        let output_path = temp.path().join("export.zip");
        fs::create_dir_all(&source_root).expect("create source root");
        fs::write(source_root.join("settings.json"), b"{}").expect("write source file");
        fs::write(&output_path, b"keep me").expect("write existing output");

        let mut report_progress = |_stage: &str, _progress_percent: f32, _message: &str| {};
        let result = run_export_data_archive(
            &source_root,
            &output_path,
            &mut report_progress,
            &|| false,
            |_| Ok(Personas::new()),
        );

        assert!(result.is_err());
        assert_eq!(
            fs::read(&output_path).expect("read existing output"),
            b"keep me"
        );
    }

    #[test]
    fn export_settings_repairs_the_projection_without_rewriting_sources() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let source_root = temp.path().join("source");
        let output_path = temp.path().join("export.zip");
        fs::create_dir_all(source_root.join("settings")).unwrap();
        fs::write(source_root.join(CORE_FILE), br#"{"zeta":1,"alpha":2}"#).unwrap();
        let presets_path = source_root.join(tt_contracts::settings::PRESETS_FILE);
        let presets = br#"{"oai_settings":{"prompts":[null,{"identifier":"main"}]}}"#;
        fs::write(&presets_path, presets).unwrap();

        run_export_user_backup_archive(
            &source_root,
            &output_path,
            false,
            None,
            &mut |_, _, _| {},
            &|| false,
            |_| Ok(Personas::new()),
        )
        .unwrap();
        let mut archive = zip::ZipArchive::new(File::open(&output_path).unwrap()).unwrap();
        let settings = std::io::read_to_string(archive.by_name(CORE_FILE).unwrap()).unwrap();
        assert!(
            settings.starts_with("{\n    \"zeta\": 1,\n    \"alpha\": 2,\n    \"oai_settings\""),
            "{settings}"
        );
        let settings: serde_json::Value = serde_json::from_str(&settings).unwrap();
        assert_eq!(
            settings["oai_settings"]["prompts"],
            serde_json::json!([{"identifier": "main"}]),
        );
        assert_eq!(fs::read(presets_path).unwrap(), presets);
    }

    #[test]
    fn export_progress_is_weighted_by_file_bytes() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let source_root = temp.path().join("source");
        let output_path = temp.path().join("export.zip");
        fs::create_dir_all(&source_root).expect("create source root");
        fs::write(source_root.join("a.json"), b"a").expect("write small source file");
        fs::write(source_root.join("b.json"), vec![b'b'; 99]).expect("write large source file");

        let mut reports = Vec::new();
        let mut report_progress = |stage: &str, percent: f32, _message: &str| {
            if stage == "zipping" {
                reports.push(percent);
            }
        };
        run_export_data_archive(
            &source_root,
            &output_path,
            &mut report_progress,
            &|| false,
            |_| Ok(Personas::new()),
        )
        .expect("export archive");

        assert!(reports.iter().any(|percent| (3.8..4.1).contains(percent)));
        assert_eq!(reports.last().copied(), Some(96.0));
    }

    #[test]
    fn user_backup_with_structured_files_excludes_deleted_legacy_presets_but_keeps_other_files() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let user_root = temp.path().join("default-user");
        fs::create_dir_all(user_root.join("OpenAI Settings")).unwrap();
        fs::create_dir_all(user_root.join("instruct")).unwrap();
        fs::create_dir_all(user_root.join("movingUI")).unwrap();

        fs::write(
            user_root.join("OpenAI Settings/Deleted.json"),
            br#"{"name":"Deleted","temperature":0.2}"#,
        )
        .unwrap();
        fs::write(
            user_root.join("OpenAI Settings/Kept.json"),
            br#"{"name":"Kept","temperature":0.1}"#,
        )
        .unwrap();
        fs::write(
            user_root.join("OpenAI Settings/notes.txt"),
            b"keep non-json asset",
        )
        .unwrap();
        fs::write(
            user_root.join("instruct/DeletedInstruct.json"),
            br#"{"name":"DeletedInstruct"}"#,
        )
        .unwrap();
        fs::write(
            user_root.join("movingUI/DeletedLayout.json"),
            br#"{"name":"DeletedLayout","panel":"right"}"#,
        )
        .unwrap();
        fs::write(
            user_root.join("movingUI/Layout.json"),
            br#"{"name":"Layout","panel":"left"}"#,
        )
        .unwrap();

        let sqlite_kept = br#"{"name":"Kept","temperature":0.9}"#.to_vec();
        let sqlite_layout = br#"{"name":"Layout","panel":"center"}"#.to_vec();
        let structured_output = temp.path().join("sqlite-user-backup.zip");
        let mut stream_presets = |sink: &mut dyn StructuredExportSink| {
            sink.write_entry("OpenAI Settings/Kept.json", &sqlite_kept)?;
            sink.write_entry("movingUI/Layout.json", &sqlite_layout)?;
            Ok(())
        };
        run_export_user_backup_archive(
            &user_root,
            &structured_output,
            false,
            Some(&mut stream_presets),
            &mut |_, _, _| {},
            &|| false,
            |_| Ok(Personas::new()),
        )
        .expect("export sqlite-authoritative user backup");

        let mut structured_archive =
            zip::ZipArchive::new(File::open(&structured_output).unwrap()).unwrap();
        let structured_names: Vec<String> = structured_archive
            .file_names()
            .map(|name| name.unwrap().into_owned())
            .collect();
        assert!(
            !structured_names.contains(&"OpenAI Settings/Deleted.json".to_string()),
            "deleted physical OpenAI preset must not leak into SQLite user backup: {structured_names:?}"
        );
        assert!(
            !structured_names.contains(&"instruct/DeletedInstruct.json".to_string()),
            "deleted physical instruct preset must not leak into SQLite user backup: {structured_names:?}"
        );
        assert!(
            !structured_names.contains(&"movingUI/DeletedLayout.json".to_string()),
            "deleted physical movingUI preset must not leak into SQLite user backup: {structured_names:?}"
        );
        assert!(structured_names.contains(&"OpenAI Settings/Kept.json".to_string()));
        assert!(structured_names.contains(&"OpenAI Settings/notes.txt".to_string()));
        assert!(structured_names.contains(&"movingUI/Layout.json".to_string()));

        let mut kept_bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut structured_archive
                .by_name("OpenAI Settings/Kept.json")
                .unwrap(),
            &mut kept_bytes,
        )
        .unwrap();
        assert_eq!(kept_bytes, sqlite_kept);

        let mut layout_bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut structured_archive.by_name("movingUI/Layout.json").unwrap(),
            &mut layout_bytes,
        )
        .unwrap();
        assert_eq!(layout_bytes, sqlite_layout);

        // Legacy mode (structured_files == None) continues exporting physical preset files from disk.
        let legacy_output = temp.path().join("legacy-user-backup.zip");
        run_export_user_backup_archive(
            &user_root,
            &legacy_output,
            false,
            None,
            &mut |_, _, _| {},
            &|| false,
            |_| Ok(Personas::new()),
        )
        .expect("export legacy user backup");

        let legacy_archive = zip::ZipArchive::new(File::open(&legacy_output).unwrap()).unwrap();
        let legacy_names: Vec<String> = legacy_archive
            .file_names()
            .map(|name| name.unwrap().into_owned())
            .collect();
        assert!(legacy_names.contains(&"OpenAI Settings/Deleted.json".to_string()));
        assert!(legacy_names.contains(&"OpenAI Settings/Kept.json".to_string()));
        assert!(legacy_names.contains(&"instruct/DeletedInstruct.json".to_string()));
        assert!(legacy_names.contains(&"movingUI/DeletedLayout.json".to_string()));
        assert!(legacy_names.contains(&"movingUI/Layout.json".to_string()));
    }

    #[test]
    fn user_backup_with_structured_files_excludes_physical_character_pngs_but_keeps_sprites() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let user_root = temp.path().join("default-user");
        fs::create_dir_all(user_root.join("characters/Alice")).unwrap();

        fs::write(user_root.join("characters/DeletedGhost.png"), b"ghost-png").unwrap();
        fs::write(user_root.join("characters/Alice.png"), b"pure-avatar-only").unwrap();
        fs::write(
            user_root.join("characters/Alice/happy.png"),
            b"sprite-happy",
        )
        .unwrap();

        let projected_alice = b"sqlite-projected-sillytavern-png".to_vec();
        let structured_output = temp.path().join("sqlite-chars-backup.zip");
        let mut stream_alice = |sink: &mut dyn StructuredExportSink| {
            sink.write_entry("characters/Alice.png", &projected_alice)
        };
        run_export_user_backup_archive(
            &user_root,
            &structured_output,
            false,
            Some(&mut stream_alice),
            &mut |_, _, _| {},
            &|| false,
            |_| Ok(Personas::new()),
        )
        .expect("export sqlite-authoritative character user backup");

        let mut archive = zip::ZipArchive::new(File::open(&structured_output).unwrap()).unwrap();
        let names: Vec<String> = archive
            .file_names()
            .map(|name| name.unwrap().into_owned())
            .collect();
        assert!(
            !names.contains(&"characters/DeletedGhost.png".to_string()),
            "deleted physical character PNG must not leak into SQLite user backup: {names:?}"
        );
        assert!(names.contains(&"characters/Alice.png".to_string()));
        assert!(
            names.contains(&"characters/Alice/happy.png".to_string()),
            "character sprite subdirectories must remain intact: {names:?}"
        );

        let mut alice_bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name("characters/Alice.png").unwrap(),
            &mut alice_bytes,
        )
        .unwrap();
        assert_eq!(alice_bytes, projected_alice);
    }

    #[test]
    fn mid_stream_cancellation_and_errors_clean_up_partial_output_archive() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let temp = tempfile::tempdir().expect("create temp dir");
        let user_root = temp.path().join("default-user");
        fs::create_dir_all(&user_root).unwrap();

        // 1. Mid-entry cancellation inside a large single streamed entry stops promptly,
        //    returns `DomainError::Cancelled("Job cancelled")`, and deletes the partial ZIP.
        let cancelled_output = temp.path().join("cancelled.zip");
        let cancel_flag = AtomicBool::new(false);
        let chunks_emitted = AtomicUsize::new(0);
        let mut progress_percents = Vec::new();
        let mut stream_large = |sink: &mut dyn StructuredExportSink| {
            sink.add_estimated_bytes((STRUCTURED_STREAM_CHUNK_BYTES * 8) as u64);
            sink.write_entry_with("chats/Alice/huge.jsonl", &mut |writer| {
                let chunk = vec![b'x'; STRUCTURED_STREAM_CHUNK_BYTES];
                for _ in 0..8 {
                    writer.write_all(&chunk).map_err(|error| {
                        DomainError::InternalError(format!("write failed: {error}"))
                    })?;
                    chunks_emitted.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            })
        };
        let mut on_progress = |stage: &str, percent: f32, _msg: &str| {
            if stage == "zipping" {
                progress_percents.push(percent);
                if percent > 20.0 {
                    cancel_flag.store(true, Ordering::SeqCst);
                }
            }
        };
        let cancel_err = run_export_user_backup_archive(
            &user_root,
            &cancelled_output,
            false,
            Some(&mut stream_large),
            &mut on_progress,
            &|| cancel_flag.load(Ordering::SeqCst),
            |_| Ok(Personas::new()),
        )
        .expect_err("mid-stream cancellation must return error");
        assert!(
            matches!(&cancel_err, DomainError::Cancelled(msg) if msg == "Job cancelled"),
            "expected Job cancelled error, got: {cancel_err:?}"
        );
        assert!(
            chunks_emitted.load(Ordering::SeqCst) < 8,
            "stream must abort before finishing all chunks, emitted={}",
            chunks_emitted.load(Ordering::SeqCst)
        );
        assert!(
            !cancelled_output.exists(),
            "partial output archive must be deleted after cancellation"
        );
        assert!(
            progress_percents.first().copied() == Some(3.0)
                && progress_percents.iter().any(|&p| p > 20.0),
            "progress must start immediately and advance during structured streaming: {progress_percents:?}"
        );

        // 2. Any domain error during structured streaming deletes the newly created partial ZIP.
        let failed_output = temp.path().join("failed.zip");
        let mut stream_failing = |sink: &mut dyn StructuredExportSink| {
            sink.write_entry("settings.json", b"{}")?;
            Err(DomainError::Conflict(
                "simulated pending avatar failure".to_string(),
            ))
        };
        let fail_err = run_export_user_backup_archive(
            &user_root,
            &failed_output,
            false,
            Some(&mut stream_failing),
            &mut |_, _, _| {},
            &|| false,
            |_| Ok(Personas::new()),
        )
        .expect_err("streaming failure must propagate");
        assert!(matches!(fail_err, DomainError::Conflict(_)));
        assert!(
            !failed_output.exists(),
            "partial output archive must be deleted after structured streaming error"
        );

        // 3. Panic unwinding mid-write still closes the file handle and deletes the partial ZIP.
        let panicked_output = temp.path().join("panicked.zip");
        let panic_result = std::panic::catch_unwind(|| {
            let mut stream_panicking = |sink: &mut dyn StructuredExportSink| {
                sink.write_entry("settings.json", b"{}")?;
                panic!("simulated mid-export panic");
            };
            let _ = run_export_user_backup_archive(
                &user_root,
                &panicked_output,
                false,
                Some(&mut stream_panicking),
                &mut |_, _, _| {},
                &|| false,
                |_| Ok(Personas::new()),
            );
        });
        assert!(panic_result.is_err(), "panic must propagate");
        assert!(
            !panicked_output.exists(),
            "PartialArchiveFileGuard must delete partial ZIP during panic unwinding"
        );
    }
}
