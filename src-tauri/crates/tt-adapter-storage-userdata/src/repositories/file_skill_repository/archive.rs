use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::Path;

use zip::ZipWriter;

use super::package::collect_skill_files;
use super::paths::normalize_skill_path;
use super::{MAX_FILES, MAX_SINGLE_FILE_BYTES, MAX_TOTAL_BYTES, MAX_ZIP_COMPRESSION_RATIO};
use crate::zipkit;
use tt_domain::errors::DomainError;

pub(super) fn extract_archive(archive_path: &Path, destination: &Path) -> Result<(), DomainError> {
    extract_archive_with_limits(
        archive_path,
        destination,
        MAX_SINGLE_FILE_BYTES,
        MAX_TOTAL_BYTES,
    )
}

fn extract_archive_with_limits(
    archive_path: &Path,
    destination: &Path,
    max_single_file_bytes: u64,
    max_total_bytes: u64,
) -> Result<(), DomainError> {
    let file = fs::File::open(archive_path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to open Skill archive '{}': {}",
            archive_path.display(),
            error
        ))
    })?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| {
        DomainError::InvalidData(format!(
            "Failed to read Skill archive '{}': {}",
            archive_path.display(),
            error
        ))
    })?;
    if archive.len() > MAX_FILES {
        return Err(DomainError::InvalidData(format!(
            "Skill archive must contain <= {MAX_FILES} entries"
        )));
    }

    let mut declared_total_bytes = 0u64;
    let mut actual_total_bytes = 0u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| {
            DomainError::InvalidData(format!("Failed to read Skill archive entry: {error}"))
        })?;
        let (entry_path, display_name) = zipkit::enclosed_zip_entry_path_with_name(&entry)?;
        let display_name = display_name.to_string();
        if entry.is_symlink() {
            return Err(DomainError::InvalidData(format!(
                "Skill archive entry cannot be a symlink: {display_name}"
            )));
        }
        if entry.size() > max_single_file_bytes {
            return Err(DomainError::InvalidData(format!(
                "Skill archive entry '{display_name}' exceeds {max_single_file_bytes} bytes"
            )));
        }
        if entry.compressed_size() > 0
            && entry.size() / entry.compressed_size() > MAX_ZIP_COMPRESSION_RATIO
        {
            return Err(DomainError::InvalidData(format!(
                "Skill archive entry '{display_name}' has an excessive compression ratio"
            )));
        }
        declared_total_bytes = declared_total_bytes
            .checked_add(entry.size())
            .ok_or_else(|| DomainError::InvalidData("Skill archive is too large".to_string()))?;
        if declared_total_bytes > max_total_bytes {
            return Err(DomainError::InvalidData(format!(
                "Skill archive exceeds {} bytes",
                max_total_bytes
            )));
        }

        let raw_path = entry_path.to_string_lossy().to_string();
        if is_ignored_archive_path(&raw_path) {
            continue;
        }
        let path = normalize_skill_path(&raw_path)?;
        if entry.is_dir() {
            fs::create_dir_all(destination.join(path)).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to create Skill archive directory '{}': {}",
                    display_name, error
                ))
            })?;
            continue;
        }

        let target = destination.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to create Skill archive parent '{}': {}",
                    parent.display(),
                    error
                ))
            })?;
        }
        let remaining_total = max_total_bytes.saturating_sub(actual_total_bytes);
        let entry_limit = max_single_file_bytes.min(remaining_total);
        let compressed_size = entry.compressed_size();
        let mut output = fs::File::create(&target).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create Skill archive file '{}': {}",
                target.display(),
                error
            ))
        })?;
        let copy_result = {
            let mut limited = (&mut entry).take(entry_limit.saturating_add(1));
            std::io::copy(&mut limited, &mut output)
        };
        drop(output);
        let copied = match copy_result {
            Ok(copied) => copied,
            Err(error) => {
                let _ = fs::remove_file(&target);
                if error.kind() == std::io::ErrorKind::InvalidData {
                    return Err(DomainError::InvalidData(format!(
                        "Failed to extract Skill archive file '{}': {}",
                        display_name, error
                    )));
                }
                return Err(DomainError::InternalError(format!(
                    "Failed to extract Skill archive file '{}': {}",
                    target.display(),
                    error
                )));
            }
        };
        if copied > entry_limit {
            let _ = fs::remove_file(&target);
            if copied > max_single_file_bytes {
                return Err(DomainError::InvalidData(format!(
                    "Skill archive entry '{display_name}' exceeds {max_single_file_bytes} bytes"
                )));
            }
            return Err(DomainError::InvalidData(format!(
                "Skill archive exceeds {max_total_bytes} bytes"
            )));
        }
        if compressed_size > 0 && copied / compressed_size > MAX_ZIP_COMPRESSION_RATIO {
            let _ = fs::remove_file(&target);
            return Err(DomainError::InvalidData(format!(
                "Skill archive entry '{display_name}' has an excessive compression ratio"
            )));
        }
        actual_total_bytes = actual_total_bytes
            .checked_add(copied)
            .ok_or_else(|| DomainError::InvalidData("Skill archive is too large".to_string()))?;
    }
    Ok(())
}

pub(super) fn export_skill_dir(root: &Path) -> Result<Vec<u8>, DomainError> {
    let files = collect_skill_files(root)?;
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for file in &files {
        let path = root.join(&file.path);
        writer
            .start_file(file.path.as_str(), zipkit::export_file_options(&path))
            .map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to add Skill export file '{}': {}",
                    file.path, error
                ))
            })?;
        let bytes = fs::read(&path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read Skill export file '{}': {}",
                path.display(),
                error
            ))
        })?;
        writer.write_all(&bytes).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to write Skill export file '{}': {}",
                file.path, error
            ))
        })?;
    }

    let cursor = writer.finish().map_err(|error| {
        DomainError::InternalError(format!("Failed to finish Skill export archive: {error}"))
    })?;
    Ok(cursor.into_inner())
}

fn is_ignored_archive_path(path: &str) -> bool {
    path.split('/').any(|segment| segment == "__MACOSX")
        || path.ends_with(".DS_Store")
        || path
            .split('/')
            .next_back()
            .is_some_and(|name| name.starts_with("._"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;

    #[test]
    fn extract_archive_rejects_spoofed_uncompressed_size_header() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let zip_path = temp.path().join("spoofed.zip");
        let dest = temp.path().join("out");
        fs::create_dir_all(&dest).expect("create dest");

        let payload = vec![b'A'; 4096];
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            writer
                .start_file(
                    "SKILL.md",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
                )
                .expect("start file");
            writer.write_all(&payload).expect("write payload");
            writer.finish().expect("finish zip");
        }
        let mut raw = buf.into_inner();

        // Spoof both local header (offset 22..26) and central directory uncompressed size to 10 bytes.
        let spoofed_size = 10u32.to_le_bytes();
        raw[22..26].copy_from_slice(&spoofed_size);
        let cd_pos = raw
            .windows(4)
            .position(|window| window == [0x50, 0x4B, 0x01, 0x02])
            .expect("central directory signature");
        raw[cd_pos + 24..cd_pos + 28].copy_from_slice(&spoofed_size);
        fs::write(&zip_path, &raw).expect("write spoofed zip");

        let err = extract_archive_with_limits(&zip_path, &dest, 64, 128)
            .expect_err("spoofed oversized stream must fail");
        assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");
        assert!(!dest.join("SKILL.md").exists());
    }
}
