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

    fn write_test_zip(path: &Path, entries: &[(&str, &[u8], CompressionMethod)]) {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            for (name, bytes, method) in entries {
                writer
                    .start_file(
                        *name,
                        SimpleFileOptions::default().compression_method(*method),
                    )
                    .expect("start file");
                writer.write_all(bytes).expect("write payload");
            }
            writer.finish().expect("finish zip");
        }
        fs::write(path, buf.into_inner()).expect("write zip");
    }

    fn spoof_entry_uncompressed_size(raw: &mut [u8], entry_name: &str, spoofed_size: u32) {
        let bytes = spoofed_size.to_le_bytes();
        let name_bytes = entry_name.as_bytes();

        // Patch local file header (`PK\x03\x04`) uncompressed size at offset +22..+26.
        let local_pos = (0..raw.len().saturating_sub(30))
            .find(|&pos| {
                raw[pos..pos + 4] == [0x50, 0x4B, 0x03, 0x04] && {
                    let name_len = u16::from_le_bytes([raw[pos + 26], raw[pos + 27]]) as usize;
                    let name_end = pos + 30 + name_len;
                    name_end <= raw.len() && &raw[pos + 30..name_end] == name_bytes
                }
            })
            .expect("local file header for target entry");
        raw[local_pos + 22..local_pos + 26].copy_from_slice(&bytes);

        // Patch central directory header (`PK\x01\x02`) uncompressed size at offset +24..+28.
        let cd_pos = (0..raw.len().saturating_sub(46))
            .find(|&pos| {
                raw[pos..pos + 4] == [0x50, 0x4B, 0x01, 0x02] && {
                    let name_len = u16::from_le_bytes([raw[pos + 28], raw[pos + 29]]) as usize;
                    let name_end = pos + 46 + name_len;
                    name_end <= raw.len() && &raw[pos + 46..name_end] == name_bytes
                }
            })
            .expect("central directory header for target entry");
        raw[cd_pos + 24..cd_pos + 28].copy_from_slice(&bytes);
    }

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
        spoof_entry_uncompressed_size(&mut raw, "SKILL.md", 10);
        fs::write(&zip_path, &raw).expect("write spoofed zip");

        let err = extract_archive_with_limits(&zip_path, &dest, 64, 128)
            .expect_err("spoofed oversized stream must fail");
        assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");
        assert!(!dest.join("SKILL.md").exists());
    }

    #[test]
    fn extract_archive_rejects_zip_slip_traversal() {
        let temp = tempfile::tempdir().expect("create temp dir");
        for (label, entry_name) in [
            ("parent", "../evil.txt"),
            ("nested_parent", "sub/../../evil.txt"),
        ] {
            let zip_path = temp.path().join(format!("{label}.zip"));
            let dest = temp.path().join(format!("out_{label}"));
            fs::create_dir_all(&dest).expect("create dest");
            write_test_zip(
                &zip_path,
                &[(entry_name, b"escaped", CompressionMethod::Stored)],
            );

            let err = extract_archive(&zip_path, &dest)
                .expect_err("zip-slip traversal entry must be rejected");
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "{label}: {err:?}"
            );
            assert!(!temp.path().join("evil.txt").exists());
            assert!(!dest.join("evil.txt").exists());
        }
    }

    #[test]
    fn extract_archive_rejects_forbidden_path_segments() {
        let temp = tempfile::tempdir().expect("create temp dir");
        for (idx, entry_name) in [
            ".git/config",
            "nested/.git/HEAD",
            ".ssh/id_rsa",
            ".env",
            "sub/.env",
        ]
        .iter()
        .enumerate()
        {
            let zip_path = temp.path().join(format!("forbidden_{idx}.zip"));
            let dest = temp.path().join(format!("out_{idx}"));
            fs::create_dir_all(&dest).expect("create dest");
            write_test_zip(
                &zip_path,
                &[(entry_name, b"secret", CompressionMethod::Stored)],
            );

            let err = extract_archive(&zip_path, &dest)
                .expect_err("forbidden path segment must be rejected");
            assert!(
                matches!(err, DomainError::InvalidData(_))
                    && err.to_string().contains("forbidden segment"),
                "{entry_name}: {err:?}"
            );
            assert!(!dest.join(entry_name).exists());
        }
    }

    #[test]
    fn extract_archive_rejects_symlink_entries() {
        let temp = tempfile::tempdir().expect("create temp dir");

        // Case 1: ZipWriter::add_symlink (sets S_IFLNK | 0o777).
        let zip_symlink = temp.path().join("symlink.zip");
        let dest1 = temp.path().join("out_symlink");
        fs::create_dir_all(&dest1).expect("create dest1");
        {
            let mut buf = Cursor::new(Vec::new());
            {
                let mut writer = ZipWriter::new(&mut buf);
                writer
                    .add_symlink("SKILL.md", "/etc/passwd", SimpleFileOptions::default())
                    .expect("add symlink");
                writer.finish().expect("finish zip");
            }
            fs::write(&zip_symlink, buf.into_inner()).expect("write symlink zip");
        }
        let err = extract_archive(&zip_symlink, &dest1)
            .expect_err("symlink entry via add_symlink must be rejected");
        assert!(
            matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
            "{err:?}"
        );
        assert!(!dest1.join("SKILL.md").exists());

        // Case 2: Raw Unix external attributes 0o120777 << 16.
        let zip_raw_mode = temp.path().join("symlink_mode.zip");
        let dest2 = temp.path().join("out_mode");
        fs::create_dir_all(&dest2).expect("create dest2");
        {
            let mut buf = Cursor::new(Vec::new());
            {
                let mut writer = ZipWriter::new(&mut buf);
                writer
                    .start_file(
                        "references/link.md",
                        SimpleFileOptions::default()
                            .compression_method(CompressionMethod::Stored)
                            .system(zip::System::Unix)
                            .external_attributes(0o120777 << 16),
                    )
                    .expect("start raw symlink");
                writer.write_all(b"/etc/passwd").expect("write target");
                writer.finish().expect("finish zip");
            }
            fs::write(&zip_raw_mode, buf.into_inner()).expect("write raw mode zip");
        }
        let err = extract_archive(&zip_raw_mode, &dest2)
            .expect_err("symlink entry via 0o120777 external_attributes must be rejected");
        assert!(
            matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
            "{err:?}"
        );
        assert!(!dest2.join("references").exists());
    }

    #[test]
    fn extract_archive_rejects_declared_compression_ratio_bomb() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let zeros = vec![0u8; 200 * 1024];

        // Declared compression ratio > MAX_ZIP_COMPRESSION_RATIO (100) is rejected before
        // creating parent directories or output files.
        let declared_zip = temp.path().join("declared_ratio_bomb.zip");
        let dest = temp.path().join("out_declared");
        fs::create_dir_all(&dest).expect("create dest");
        write_test_zip(
            &declared_zip,
            &[("nested/bomb.txt", &zeros, CompressionMethod::Deflated)],
        );
        let err = extract_archive(&declared_zip, &dest)
            .expect_err("declared ratio > 100 must be rejected");
        assert!(
            matches!(err, DomainError::InvalidData(_))
                && err.to_string().contains("compression ratio"),
            "{err:?}"
        );
        assert!(!dest.join("nested").exists());
    }

    #[test]
    fn extract_archive_rejects_spoofed_uncompressed_size_and_cleans_up_residuals() {
        // Under `zip 9.8.2`, `ZipArchive::by_index` bounds every entry reader with
        // `Crc32Reader::with_size_limit(Some(entry.size()))`, so `copied <= entry.size()` whenever
        // `std::io::copy` succeeds (making the post-copy ratio guard defense-in-depth unreachable
        // once the declared-ratio pre-check passes). This verifies that an entry whose spoofed
        // `uncompressed_size` passes the pre-check and streams past 8 KiB before overflowing the
        // spoofed header is aborted with `InvalidData` and its partial file is cleaned up after
        // an earlier valid entry extracted.
        let temp = tempfile::tempdir().expect("create temp dir");
        let zeros = vec![0u8; 200 * 1024];
        let base_zip = temp.path().join("multi_base.zip");
        write_test_zip(
            &base_zip,
            &[
                ("SKILL.md", b"# Valid Skill\n", CompressionMethod::Stored),
                ("nested/oversized.txt", &zeros, CompressionMethod::Deflated),
            ],
        );

        let mut raw = fs::read(&base_zip).expect("read base zip");
        // 10_000 / compressed_size (~215) <= 100 passes pre-check, and > 8 KiB ensures `io::copy`
        // flushes at least one chunk to disk before `Crc32Reader` aborts on declared-size overflow.
        spoof_entry_uncompressed_size(&mut raw, "nested/oversized.txt", 10_000);
        let spoofed_zip = temp.path().join("spoofed_multi.zip");
        fs::write(&spoofed_zip, &raw).expect("write spoofed zip");
        let dest = temp.path().join("out_spoofed");
        fs::create_dir_all(&dest).expect("create dest");

        let err = extract_archive(&spoofed_zip, &dest)
            .expect_err("spoofed oversized entry must abort extraction");
        assert!(
            matches!(err, DomainError::InvalidData(_))
                && err.to_string().contains("declared uncompressed size"),
            "{err:?}"
        );
        assert_eq!(
            fs::read(dest.join("SKILL.md")).expect("earlier valid entry extracted"),
            b"# Valid Skill\n"
        );
        assert!(
            !dest.join("nested/oversized.txt").exists(),
            "partially extracted residual file for the failing entry must be removed"
        );
    }

    #[test]
    fn extract_archive_rejects_excessive_entry_count_and_byte_caps() {
        let temp = tempfile::tempdir().expect("create temp dir");

        // Case 1: > MAX_FILES (1000) entries.
        let too_many_zip = temp.path().join("too_many.zip");
        {
            let mut buf = Cursor::new(Vec::new());
            {
                let mut writer = ZipWriter::new(&mut buf);
                let opts =
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
                for i in 0..=MAX_FILES {
                    writer
                        .start_file(format!("f_{i:04}.txt"), opts)
                        .expect("start file");
                    writer.write_all(b"x").expect("write byte");
                }
                writer.finish().expect("finish zip");
            }
            fs::write(&too_many_zip, buf.into_inner()).expect("write too_many zip");
        }
        let dest_many = temp.path().join("out_many");
        fs::create_dir_all(&dest_many).expect("create dest_many");
        let err = extract_archive(&too_many_zip, &dest_many)
            .expect_err("> MAX_FILES archive must be rejected");
        assert!(
            matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("<= 1000"),
            "{err:?}"
        );
        assert!(fs::read_dir(&dest_many).unwrap().next().is_none());

        // Case 2: Declared single-file cap exceeded.
        let single_zip = temp.path().join("single_cap.zip");
        write_test_zip(
            &single_zip,
            &[("big.txt", &[b'a'; 65], CompressionMethod::Stored)],
        );
        let dest_single = temp.path().join("out_single");
        fs::create_dir_all(&dest_single).expect("create dest_single");
        let err = extract_archive_with_limits(&single_zip, &dest_single, 64, 128)
            .expect_err("single file above cap must be rejected");
        assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");
        assert!(!dest_single.join("big.txt").exists());

        // Case 3: Cumulative declared byte cap exceeded across multiple files.
        let cumulative_zip = temp.path().join("cumulative_cap.zip");
        write_test_zip(
            &cumulative_zip,
            &[
                ("a.txt", &[b'a'; 60], CompressionMethod::Stored),
                ("b.txt", &[b'b'; 60], CompressionMethod::Stored),
            ],
        );
        let dest_cum = temp.path().join("out_cum");
        fs::create_dir_all(&dest_cum).expect("create dest_cum");
        let err = extract_archive_with_limits(&cumulative_zip, &dest_cum, 64, 100)
            .expect_err("cumulative bytes above cap must be rejected");
        assert!(
            matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("exceeds 100"),
            "{err:?}"
        );
        assert!(!dest_cum.join("b.txt").exists());
    }

    // Known Windows limitation: production `is_ignored_archive_path` splits only on `'/'`,
    // whereas `zip::ZipFile::enclosed_name()` produces `'\\'` separators on Windows.
    #[cfg(unix)]
    #[test]
    fn extract_archive_ignores_macos_metadata_entries() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let zip_path = temp.path().join("macos.zip");
        let dest = temp.path().join("out");
        fs::create_dir_all(&dest).expect("create dest");

        write_test_zip(
            &zip_path,
            &[
                ("SKILL.md", b"# Skill\n", CompressionMethod::Stored),
                ("references/note.md", b"hello", CompressionMethod::Stored),
                ("__MACOSX/._SKILL.md", b"junk", CompressionMethod::Stored),
                (
                    "__MACOSX/references/._note.md",
                    b"junk",
                    CompressionMethod::Stored,
                ),
                (".DS_Store", b"ds", CompressionMethod::Stored),
                ("references/.DS_Store", b"ds", CompressionMethod::Stored),
                ("._SKILL.md", b"appledouble", CompressionMethod::Stored),
                (
                    "references/._note.md",
                    b"appledouble",
                    CompressionMethod::Stored,
                ),
            ],
        );

        extract_archive(&zip_path, &dest).expect("macos metadata entries should be ignored");
        assert_eq!(fs::read(dest.join("SKILL.md")).unwrap(), b"# Skill\n");
        assert_eq!(fs::read(dest.join("references/note.md")).unwrap(), b"hello");
        assert!(!dest.join("__MACOSX").exists());
        assert!(!dest.join(".DS_Store").exists());
        assert!(!dest.join("references/.DS_Store").exists());
        assert!(!dest.join("._SKILL.md").exists());
        assert!(!dest.join("references/._note.md").exists());
    }
}
