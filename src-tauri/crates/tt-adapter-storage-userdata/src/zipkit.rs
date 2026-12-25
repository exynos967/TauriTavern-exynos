use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use zip::read::ZipFile;
use zip::write::SimpleFileOptions as FileOptions;
use zip::{CompressionMethod, ZipArchive};

use tt_adapter_storage_core::file_system::{replace_file_blocking, unique_temp_path};
use tt_domain::errors::DomainError;

pub(crate) use crate::blocking::run_blocking;

/// Applies to the whole archive; a single blank image can exceed it.
const MAX_EXPANSION_RATIO: u64 = 100;
/// Hard ceiling on total bytes extracted from a single media archive.
const MAX_TOTAL_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;
const DEFLATE_TEXT_COMPRESSION_LEVEL: i64 = 1;
const DEFLATE_TEXT_EXTENSIONS: &[&str] = &[
    "json", "jsonl", "txt", "md", "csv", "html", "css", "js", "yaml", "yml", "log", "sse",
];

pub(crate) fn export_file_options(path: impl AsRef<Path>) -> FileOptions {
    let path = path.as_ref();
    let ext = path.extension().and_then(|ext| ext.to_str());
    if let Some(ext) = ext
        && DEFLATE_TEXT_EXTENSIONS
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate))
    {
        return FileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(DEFLATE_TEXT_COMPRESSION_LEVEL))
            .unix_permissions(0o644);
    }

    FileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o644)
}

pub(crate) fn enclosed_zip_entry_path_with_name<'a, R: Read + ?Sized>(
    entry: &'a ZipFile<'_, R>,
) -> Result<(PathBuf, Cow<'a, str>), DomainError> {
    let name = entry.name().map_err(|error| {
        DomainError::InvalidData(format!("Invalid archive entry name: {error}"))
    })?;
    let path = entry
        .enclosed_name()
        .ok_or_else(|| DomainError::InvalidData(format!("Invalid archive entry path: {name}")))?;
    Ok((path, name))
}

pub(crate) struct MediaArchive {
    zip: ZipArchive<File>,
    remaining_expansion_bytes: u64,
    remaining_total_bytes: u64,
    max_total_bytes: u64,
}

impl MediaArchive {
    pub(crate) fn open(path: &Path) -> Result<Self, DomainError> {
        Self::open_with_max_total_bytes(path, MAX_TOTAL_EXTRACTED_BYTES)
    }

    fn open_with_max_total_bytes(path: &Path, max_total_bytes: u64) -> Result<Self, DomainError> {
        let open_error =
            |error| DomainError::file_io("Open archive", path.display().to_string(), error);
        let file = File::open(path).map_err(open_error)?;
        let archive_bytes = file.metadata().map_err(open_error)?.len();
        Ok(Self {
            zip: ZipArchive::new(file).map_err(invalid_archive)?,
            remaining_expansion_bytes: archive_bytes.saturating_mul(MAX_EXPANSION_RATIO),
            remaining_total_bytes: max_total_bytes,
            max_total_bytes,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.zip.len()
    }

    pub(crate) fn entry(&mut self, index: usize) -> Result<ZipFile<'_, File>, DomainError> {
        self.zip.by_index(index).map_err(invalid_archive)
    }

    pub(crate) fn index_of(&self, name: &str) -> Option<usize> {
        self.zip.index_for_name(name)
    }

    pub(crate) fn read(&mut self, index: usize) -> Result<Vec<u8>, DomainError> {
        self.reserve_many([index])?;
        let mut bytes = Vec::new();
        self.copy_entry(index, &mut bytes)?;
        Ok(bytes)
    }

    /// Extracts entries into sibling temp files without touching any target path until
    /// [`StagedExtraction::publish`] is called. Dropping the returned guard removes all staged
    /// temp files and any empty directories created during staging.
    pub(crate) fn stage(
        &mut self,
        files: &[(usize, PathBuf)],
    ) -> Result<StagedExtraction, DomainError> {
        self.stage_labeled(files, "archive entry", true)
    }

    /// Replaces no target until every entry has been extracted.
    #[allow(dead_code)]
    pub(crate) fn extract(&mut self, files: &[(usize, PathBuf)]) -> Result<(), DomainError> {
        self.extract_labeled(files, "archive entry")
    }

    /// Replaces no target until every entry has been extracted, tagging per-entry errors with
    /// `entry_label` and target filename.
    pub(crate) fn extract_labeled(
        &mut self,
        files: &[(usize, PathBuf)],
        entry_label: &str,
    ) -> Result<(), DomainError> {
        self.stage_labeled(files, entry_label, false)?.publish()
    }

    fn stage_labeled(
        &mut self,
        files: &[(usize, PathBuf)],
        entry_label: &str,
        remove_empty_dirs_on_drop: bool,
    ) -> Result<StagedExtraction, DomainError> {
        self.reserve_many(files.iter().map(|(index, _)| *index))?;

        let mut staged = StagedExtraction {
            files: StagedFiles(Vec::with_capacity(files.len())),
            targets: Vec::with_capacity(files.len()),
            created_dirs: Vec::new(),
            remove_empty_dirs_on_drop,
        };
        for (index, target) in files {
            let write_error =
                |error| DomainError::file_io("Extract", target.display().to_string(), error);
            if target.is_dir() {
                return Err(write_error(io::Error::new(
                    ErrorKind::IsADirectory,
                    "target path is a directory",
                )));
            }
            if let Some(directory) = target.parent().filter(|dir| !dir.as_os_str().is_empty()) {
                if remove_empty_dirs_on_drop {
                    ensure_dir_tracking(directory, &mut staged.created_dirs)
                        .map_err(write_error)?;
                } else {
                    fs::create_dir_all(directory).map_err(write_error)?;
                }
            }
            let temp = unique_temp_path(target);
            let mut output = File::create_new(&temp).map_err(write_error)?;
            staged.files.0.push(temp);
            staged.targets.push(target.clone());
            self.copy_entry(*index, &mut output).map_err(|error| {
                let name = target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("entry");
                match error {
                    DomainError::InvalidData(detail) => DomainError::InvalidData(format!(
                        "Failed to extract {entry_label} '{name}': {detail}"
                    )),
                    DomainError::InternalError(detail) => DomainError::InternalError(format!(
                        "Failed to extract {entry_label} '{name}': {detail}"
                    )),
                    other => other,
                }
            })?;
        }
        Ok(staged)
    }

    fn reserve_many(
        &mut self,
        indices: impl IntoIterator<Item = usize>,
    ) -> Result<(), DomainError> {
        let max_total_bytes = self.max_total_bytes;
        let mut total = 0u64;
        for index in indices {
            let entry = self.entry(index)?;
            if entry.is_symlink() {
                return Err(symlink_entry_error(&entry));
            }
            let size = entry.size();
            total = total.checked_add(size).ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Archive exceeds maximum extracted size of {max_total_bytes} bytes"
                ))
            })?;
        }
        let next_expansion = self
            .remaining_expansion_bytes
            .checked_sub(total)
            .ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Archive expands to more than {MAX_EXPANSION_RATIO} times its size"
                ))
            })?;
        let next_total = self
            .remaining_total_bytes
            .checked_sub(total)
            .ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Archive exceeds maximum extracted size of {max_total_bytes} bytes"
                ))
            })?;
        self.remaining_expansion_bytes = next_expansion;
        self.remaining_total_bytes = next_total;
        Ok(())
    }

    /// An entry can hold more than the size it declares or disguise a symlink.
    fn copy_entry(&mut self, index: usize, output: &mut impl Write) -> Result<(), DomainError> {
        let entry = self.entry(index)?;
        if entry.is_symlink() {
            return Err(symlink_entry_error(&entry));
        }
        let size = entry.size();
        match io::copy(&mut entry.take(size.saturating_add(1)), output) {
            Ok(written) if written == size => Ok(()),
            Ok(_) => Err(DomainError::InvalidData(
                "Archive is damaged: an entry has the wrong size".to_string(),
            )),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::InvalidData | ErrorKind::InvalidInput | ErrorKind::UnexpectedEof
                ) =>
            {
                Err(DomainError::InvalidData(format!(
                    "Archive is damaged: {error}"
                )))
            }
            Err(error) => Err(DomainError::InternalError(format!(
                "Failed to extract archive: {error}"
            ))),
        }
    }
}

struct StagedFiles(Vec<PathBuf>);

impl Drop for StagedFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) struct StagedExtraction {
    files: StagedFiles,
    targets: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
    remove_empty_dirs_on_drop: bool,
}

impl StagedExtraction {
    pub(crate) fn publish(mut self) -> Result<(), DomainError> {
        let mut publish_error = None;
        for (temp, target) in self.files.0.drain(..).zip(self.targets.drain(..)) {
            if publish_error.is_none() {
                if let Err(error) = replace_file_blocking(&temp, &target) {
                    let _ = fs::remove_file(&temp);
                    publish_error = Some(error);
                }
            } else {
                let _ = fs::remove_file(&temp);
            }
        }
        if let Some(error) = publish_error {
            if self.remove_empty_dirs_on_drop {
                for dir in self.created_dirs.drain(..).rev() {
                    let _ = fs::remove_dir(&dir);
                }
            }
            return Err(error);
        }
        self.created_dirs.clear();
        Ok(())
    }
}

impl Drop for StagedExtraction {
    fn drop(&mut self) {
        for path in self.files.0.drain(..) {
            let _ = fs::remove_file(&path);
        }
        if self.remove_empty_dirs_on_drop {
            for dir in self.created_dirs.drain(..).rev() {
                let _ = fs::remove_dir(&dir);
            }
        }
    }
}

fn ensure_dir_tracking(directory: &Path, created_dirs: &mut Vec<PathBuf>) -> io::Result<()> {
    if directory.as_os_str().is_empty() || directory.exists() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cursor = Some(directory);
    while let Some(dir) = cursor {
        if dir.as_os_str().is_empty() || dir.exists() {
            break;
        }
        missing.push(dir.to_path_buf());
        cursor = dir.parent();
    }
    fs::create_dir_all(directory)?;
    for dir in missing.into_iter().rev() {
        created_dirs.push(dir);
    }
    Ok(())
}

fn symlink_entry_error<R: Read + ?Sized>(entry: &ZipFile<'_, R>) -> DomainError {
    let name = entry
        .name()
        .map(Cow::into_owned)
        .unwrap_or_else(|_| "<invalid utf-8>".to_string());
    DomainError::InvalidData(format!("Archive entry cannot be a symlink: {name}"))
}

fn invalid_archive(error: zip::result::ZipError) -> DomainError {
    DomainError::InvalidData(format!("Failed to read archive: {error}"))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::{Cursor, Write};
    use std::path::Path;

    use tt_domain::errors::DomainError;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::{MediaArchive, StagedFiles};

    fn write_zip(path: &Path, method: CompressionMethod, entries: &[(&str, &[u8])]) {
        let file = File::create(path).expect("create zip");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(method);
        for (name, bytes) in entries {
            writer.start_file(*name, options).expect("start entry");
            writer.write_all(bytes).expect("write entry");
        }
        writer.finish().expect("finish zip");
    }

    #[test]
    fn media_archive_reads_and_extracts_entries_atomically() {
        let temp = tempfile::tempdir().expect("tempdir");
        let archive_path = temp.path().join("media.zip");
        write_zip(
            &archive_path,
            CompressionMethod::Deflated,
            &[
                ("card.json", br#"{"name":"Alice"}"#),
                ("assets/joy.png", b"joy-bytes"),
                ("assets/sad.webp", b"sad-bytes"),
            ],
        );

        let mut archive = MediaArchive::open(&archive_path).expect("open archive");
        assert_eq!(archive.len(), 3);
        let card_idx = archive.index_of("card.json").expect("card.json index");
        assert_eq!(
            archive.read(card_idx).expect("read card.json"),
            br#"{"name":"Alice"}"#
        );

        let out_dir = temp.path().join("out/sprites");
        let joy_idx = archive.index_of("assets/joy.png").expect("joy index");
        let sad_idx = archive.index_of("assets/sad.webp").expect("sad index");
        archive
            .extract(&[
                (joy_idx, out_dir.join("joy.png")),
                (sad_idx, out_dir.join("sad.webp")),
            ])
            .expect("extract sprites");

        assert_eq!(fs::read(out_dir.join("joy.png")).unwrap(), b"joy-bytes");
        assert_eq!(fs::read(out_dir.join("sad.webp")).unwrap(), b"sad-bytes");

        // No stray temp files remain after atomic publish.
        let mut entries: Vec<_> = fs::read_dir(&out_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["joy.png", "sad.webp"]);
    }

    #[test]
    fn media_archive_rejects_inflation_bomb_before_writing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let archive_path = temp.path().join("bomb.zip");
        let zeros = vec![0u8; 64 * 1024];
        write_zip(
            &archive_path,
            CompressionMethod::Deflated,
            &[("bomb.png", &zeros)],
        );

        let mut archive = MediaArchive::open(&archive_path).expect("open bomb");
        let idx = archive.index_of("bomb.png").expect("bomb index");
        let err = archive
            .read(idx)
            .expect_err("100x inflation bomb must be rejected");
        assert!(
            matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("100 times"),
            "{err:?}"
        );

        let dest = temp.path().join("never_created/bomb.png");
        let err = archive
            .extract(&[(idx, dest.clone())])
            .expect_err("extract must reject inflation bomb");
        assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");
        assert!(!dest.parent().unwrap().exists());
    }

    #[test]
    fn media_archive_enforces_total_extracted_bytes_upper_bound() {
        let temp = tempfile::tempdir().expect("tempdir");
        let archive_path = temp.path().join("stored.zip");
        // Stored (1:1 ratio) passes the 100x expansion guard but trips the total-bytes ceiling.
        let payload = vec![b'a'; 512];
        write_zip(
            &archive_path,
            CompressionMethod::Stored,
            &[("a.bin", &payload), ("b.bin", &payload)],
        );

        let mut archive =
            MediaArchive::open_with_max_total_bytes(&archive_path, 700).expect("open archive");
        let a_idx = archive.index_of("a.bin").expect("a index");
        let b_idx = archive.index_of("b.bin").expect("b index");

        // Extracting both at once exceeds 700 bytes and leaves the budget intact.
        let out_dir = temp.path().join("out");
        let err = archive
            .extract(&[
                (a_idx, out_dir.join("a.bin")),
                (b_idx, out_dir.join("b.bin")),
            ])
            .expect_err("combined size exceeds max_total_bytes");
        assert!(
            matches!(err, DomainError::InvalidData(_))
                && err.to_string().contains("maximum extracted size"),
            "{err:?}"
        );
        assert!(!out_dir.exists());

        // Single entry (512 <= 700) still succeeds, then the second (512 > 188 remaining) fails.
        assert_eq!(archive.read(a_idx).expect("read a").len(), 512);
        let err = archive
            .read(b_idx)
            .expect_err("cumulative reads exceed max_total_bytes");
        assert!(
            matches!(err, DomainError::InvalidData(_))
                && err.to_string().contains("maximum extracted size"),
            "{err:?}"
        );
    }

    #[test]
    fn media_archive_rejects_declared_size_mismatch_and_cleans_staged_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            writer
                .start_file(
                    "good.png",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                )
                .expect("start good");
            writer.write_all(b"good-data").expect("write good");
            writer
                .start_file(
                    "spoofed.png",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
                )
                .expect("start spoofed");
            writer
                .write_all(&vec![0u8; 4096])
                .expect("write spoofed payload");
            writer.finish().expect("finish zip");
        }

        let mut raw = buf.into_inner();
        // Patch uncompressed size of the second entry ("spoofed.png") to 16 bytes in both local
        // and central directory headers.
        let second_local = raw[4..]
            .windows(4)
            .position(|w| w == [0x50, 0x4B, 0x03, 0x04])
            .expect("second local header")
            + 4;
        let first_cd = raw
            .windows(4)
            .position(|w| w == [0x50, 0x4B, 0x01, 0x02])
            .expect("first central dir header");
        let second_cd = raw[first_cd + 4..]
            .windows(4)
            .position(|w| w == [0x50, 0x4B, 0x01, 0x02])
            .expect("second central dir header")
            + first_cd
            + 4;
        let spoofed = 16u32.to_le_bytes();
        raw[second_local + 22..second_local + 26].copy_from_slice(&spoofed);
        raw[second_cd + 24..second_cd + 28].copy_from_slice(&spoofed);

        let archive_path = temp.path().join("spoofed.zip");
        fs::write(&archive_path, &raw).expect("write spoofed zip");

        let mut archive = MediaArchive::open(&archive_path).expect("open spoofed zip");
        let good_idx = archive.index_of("good.png").expect("good index");
        let spoofed_idx = archive.index_of("spoofed.png").expect("spoofed index");

        let out_dir = temp.path().join("out");
        let err = archive
            .extract(&[
                (good_idx, out_dir.join("good.png")),
                (spoofed_idx, out_dir.join("spoofed.png")),
            ])
            .expect_err("declared-size mismatch must be rejected");
        let msg = err.to_string();
        assert!(
            matches!(err, DomainError::InvalidData(_))
                && (msg.contains("wrong size") || msg.contains("declared uncompressed size")),
            "{err:?}"
        );

        // StagedFiles RAII drop must remove staged temp files for both entries and leave zero
        // published targets.
        assert!(
            fs::read_dir(&out_dir).unwrap().next().is_none(),
            "failed extraction must leave zero staged or published files"
        );

        // Also test declared size LARGER than actual payload (truncated / over-declared header).
        let over_declared = 8192u32.to_le_bytes();
        raw[second_local + 22..second_local + 26].copy_from_slice(&over_declared);
        raw[second_cd + 24..second_cd + 28].copy_from_slice(&over_declared);
        let over_path = temp.path().join("over_declared.zip");
        fs::write(&over_path, &raw).expect("write over-declared zip");

        let mut over_archive = MediaArchive::open(&over_path).expect("open over-declared zip");
        let over_idx = over_archive
            .index_of("spoofed.png")
            .expect("over spoofed index");
        let err = over_archive
            .read(over_idx)
            .expect_err("over-declared size must be rejected");
        assert!(
            matches!(err, DomainError::InvalidData(_))
                && err.to_string().contains("Archive is damaged"),
            "{err:?}"
        );
    }

    #[test]
    fn media_archive_rejects_symlink_entries_in_read_extract_and_copy_entry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let archive_path = temp.path().join("symlinks.zip");
        {
            let file = File::create(&archive_path).expect("create zip");
            let mut writer = ZipWriter::new(file);
            writer
                .start_file(
                    "ok.png",
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                )
                .expect("start ok");
            writer.write_all(b"ok").expect("write ok");
            writer
                .add_symlink("link.png", "/etc/passwd", SimpleFileOptions::default())
                .expect("add symlink");
            writer
                .start_file(
                    "raw_link.png",
                    SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Stored)
                        .system(zip::System::Unix)
                        .external_attributes(0o120777 << 16),
                )
                .expect("start raw symlink");
            writer
                .write_all(b"/etc/shadow")
                .expect("write raw symlink target");
            writer.finish().expect("finish zip");
        }

        let mut archive = MediaArchive::open(&archive_path).expect("open symlinks zip");
        let ok_idx = archive.index_of("ok.png").expect("ok index");
        let link_idx = archive.index_of("link.png").expect("link index");
        let raw_link_idx = archive.index_of("raw_link.png").expect("raw_link index");

        for idx in [link_idx, raw_link_idx] {
            let err = archive
                .read(idx)
                .expect_err("read must reject symlink entry");
            assert!(
                matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
                "{err:?}"
            );

            let mut sink = Vec::new();
            let err = archive
                .copy_entry(idx, &mut sink)
                .expect_err("copy_entry must directly reject symlink entry");
            assert!(
                matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
                "{err:?}"
            );
            assert!(sink.is_empty());
        }

        let out_dir = temp.path().join("out");
        let err = archive
            .extract(&[
                (ok_idx, out_dir.join("ok.png")),
                (link_idx, out_dir.join("link.png")),
            ])
            .expect_err("extract must reject symlink entry atomically");
        assert!(
            matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
            "{err:?}"
        );
        assert!(!out_dir.exists());
    }

    #[test]
    fn staged_files_drop_removes_temp_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let a = temp.path().join("a.tmp");
        let b = temp.path().join("b.tmp");
        fs::write(&a, b"1").expect("write a");
        fs::write(&b, b"2").expect("write b");

        {
            let _staged = StagedFiles(vec![a.clone(), b.clone()]);
            assert!(a.exists() && b.exists());
        }

        assert!(!a.exists());
        assert!(!b.exists());
    }

    #[test]
    fn media_archive_stage_rolls_back_temps_and_new_dirs_on_drop_and_publishes_cleanly() {
        let temp = tempfile::tempdir().expect("tempdir");
        let archive_path = temp.path().join("staged.zip");
        write_zip(
            &archive_path,
            CompressionMethod::Stored,
            &[("a.png", b"new-a"), ("b.png", b"new-b")],
        );

        let existing_dir = temp.path().join("existing");
        fs::create_dir_all(&existing_dir).expect("create existing dir");
        fs::write(existing_dir.join("a.png"), b"old-a").expect("write old a");
        let fresh_dir = temp.path().join("fresh/nested");

        {
            let mut archive = MediaArchive::open(&archive_path).expect("open archive");
            let a_idx = archive.index_of("a.png").unwrap();
            let b_idx = archive.index_of("b.png").unwrap();
            let _staged = archive
                .stage(&[
                    (a_idx, existing_dir.join("a.png")),
                    (b_idx, fresh_dir.join("b.png")),
                ])
                .expect("stage entries");
            // Existing target must stay untouched before publish.
            assert_eq!(fs::read(existing_dir.join("a.png")).unwrap(), b"old-a");
            assert!(!fresh_dir.join("b.png").exists());
        }

        // Dropping without publish restores exact pre-stage state.
        assert_eq!(fs::read(existing_dir.join("a.png")).unwrap(), b"old-a");
        assert!(!temp.path().join("fresh").exists());
        let existing_names: Vec<_> = fs::read_dir(&existing_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(existing_names, vec!["a.png"]);

        // Now stage and publish.
        let mut archive = MediaArchive::open(&archive_path).expect("reopen archive");
        let a_idx = archive.index_of("a.png").unwrap();
        let b_idx = archive.index_of("b.png").unwrap();
        archive
            .stage(&[
                (a_idx, existing_dir.join("a.png")),
                (b_idx, fresh_dir.join("b.png")),
            ])
            .expect("stage entries")
            .publish()
            .expect("publish entries");
        assert_eq!(fs::read(existing_dir.join("a.png")).unwrap(), b"new-a");
        assert_eq!(fs::read(fresh_dir.join("b.png")).unwrap(), b"new-b");
    }
}
