use std::fs::File;
use std::io::Write;
use std::path::Path;

use tt_domain::errors::DomainError;
use tt_ports::repositories::sprite_repository::{SpriteName, SpriteRepository, SpriteSet};
use zip::CompressionMethod;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::FileSpriteRepository;

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).expect("create zip");
    let mut writer = ZipWriter::new(file);
    for (name, bytes) in entries {
        writer
            .start_file(
                *name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            )
            .expect("start zip entry");
        writer.write_all(bytes).expect("write zip entry");
    }
    writer.finish().expect("finish zip");
}

#[tokio::test]
async fn upload_list_replace_and_delete_follow_sprite_stem_semantics() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let repository = FileSpriteRepository::new(characters.clone());
    let set = SpriteSet::parse("Alice/formal").expect("sprite set");
    let name = SpriteName::parse("joy").expect("sprite name");

    assert!(
        repository
            .list(&set)
            .await
            .expect("missing list")
            .is_empty()
    );
    let missing = SpriteSet::parse("Missing").expect("missing set");
    assert!(matches!(
        repository.delete(&missing, &name).await,
        Err(DomainError::NotFound(_))
    ));

    let first = temp.path().join("first.png");
    tokio::fs::write(&first, b"png").await.expect("write png");
    repository
        .upload(&set, &name, "first.png", &first)
        .await
        .expect("upload png");

    let second = temp.path().join("second.webp");
    tokio::fs::write(&second, b"webp")
        .await
        .expect("write webp");
    repository
        .upload(&set, &name, "second.webp", &second)
        .await
        .expect("replace with webp");
    tokio::fs::write(characters.join("Alice/formal/readme.txt"), b"ignored")
        .await
        .expect("write non-image");

    let sprites = repository.list(&set).await.expect("list sprites");
    assert_eq!(
        sprites
            .iter()
            .map(|sprite| sprite.file_name.as_str())
            .collect::<Vec<_>>(),
        vec!["joy.webp"]
    );
    assert!(!characters.join("Alice/formal/joy.png").exists());
    assert_eq!(
        tokio::fs::read(characters.join("Alice/formal/joy.webp"))
            .await
            .expect("read replacement"),
        b"webp"
    );

    repository.delete(&set, &name).await.expect("delete sprite");
    assert!(
        repository
            .list(&set)
            .await
            .expect("list after delete")
            .is_empty()
    );
}

#[tokio::test]
async fn sprite_pack_flattens_images_and_ignores_unselected_limits() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let set_dir = characters.join("Alice");
    std::fs::create_dir_all(&set_dir).expect("create set");
    std::fs::write(set_dir.join("joy.gif"), b"old").expect("write old sprite");

    let archive = temp.path().join("sprites.zip");
    let ignored = vec![0; 64 * 1024];
    write_zip(
        &archive,
        &[
            ("joy.png", b"new"),
            ("wrapper/sad.webp", b"sad"),
            ("readme.txt", &ignored),
            ("__MACOSX/._joy.png", b"ignored"),
        ],
    );

    let repository = FileSpriteRepository::new(characters.clone());
    let set = SpriteSet::parse("Alice").expect("sprite set");
    assert_eq!(
        repository
            .upload_pack(&set, &archive)
            .await
            .expect("import pack"),
        2
    );
    assert_eq!(std::fs::read(set_dir.join("joy.png")).unwrap(), b"new");
    assert_eq!(std::fs::read(set_dir.join("sad.webp")).unwrap(), b"sad");
    assert!(!set_dir.join("joy.gif").exists());
}

#[tokio::test]
async fn sprite_pack_rejects_unsafe_images_before_writing() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let repository = FileSpriteRepository::new(characters.clone());
    let set = SpriteSet::parse("Alice").expect("sprite set");

    let archive = temp.path().join("escape.zip");
    write_zip(&archive, &[("../joy.png", b"image")]);
    assert!(repository.upload_pack(&set, &archive).await.is_err());
    assert!(!characters.join("Alice").exists());

    let archive = temp.path().join("bomb.zip");
    let compressed = vec![0; 64 * 1024];
    write_zip(&archive, &[("joy.png", &compressed)]);
    assert!(repository.upload_pack(&set, &archive).await.is_err());
    assert!(!characters.join("Alice").exists());
}

#[tokio::test]
async fn sprite_pack_rejects_symlink_entries_before_writing() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let repository = FileSpriteRepository::new(characters.clone());
    let set = SpriteSet::parse("Alice").expect("sprite set");

    // Case 1: Image symlink created via add_symlink.
    let symlink_img = temp.path().join("symlink_img.zip");
    {
        let file = File::create(&symlink_img).expect("create zip");
        let mut writer = ZipWriter::new(file);
        writer
            .add_symlink("joy.png", "/etc/passwd", SimpleFileOptions::default())
            .expect("add symlink");
        writer.finish().expect("finish zip");
    }
    let err = repository
        .upload_pack(&set, &symlink_img)
        .await
        .expect_err("image symlink entry must be rejected");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
        "{err:?}"
    );
    assert!(!characters.join("Alice").exists());

    // Case 2: Raw Unix external_attributes 0o120777 << 16 on non-image alongside valid image.
    let raw_symlink = temp.path().join("raw_symlink.zip");
    {
        let file = File::create(&raw_symlink).expect("create zip");
        let mut writer = ZipWriter::new(file);
        writer
            .start_file("joy.png", SimpleFileOptions::default())
            .expect("start joy.png");
        writer.write_all(b"png").expect("write joy.png");
        writer
            .start_file(
                "notes.txt",
                SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .system(zip::System::Unix)
                    .external_attributes(0o120777 << 16),
            )
            .expect("start symlink");
        writer.write_all(b"/etc/passwd").expect("write target");
        writer.finish().expect("finish zip");
    }
    let err = repository
        .upload_pack(&set, &raw_symlink)
        .await
        .expect_err("0o120777 symlink entry must be rejected atomically");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
        "{err:?}"
    );
    assert!(!characters.join("Alice").exists());
}

#[tokio::test]
async fn sprite_pack_rejects_case_insensitive_duplicate_stems_atomically() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let repository = FileSpriteRepository::new(characters.clone());
    let fresh_set = SpriteSet::parse("Fresh").expect("fresh set");

    let dup_archive = temp.path().join("dup.zip");
    write_zip(&dup_archive, &[("joy.png", b"a"), ("JOY.webp", b"b")]);
    let err = repository
        .upload_pack(&fresh_set, &dup_archive)
        .await
        .expect_err("case-insensitive duplicate stem must be rejected");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("duplicate"),
        "{err:?}"
    );
    assert!(!characters.join("Fresh").exists());

    // Existing destination remains untouched when duplicate stems appear in nested folders.
    let existing_dir = characters.join("Existing");
    std::fs::create_dir_all(&existing_dir).expect("create existing dir");
    std::fs::write(existing_dir.join("keep.png"), b"keep").expect("write keep.png");
    let nested_dup = temp.path().join("nested_dup.zip");
    write_zip(&nested_dup, &[("a/sad.png", b"1"), ("b/SAD.gif", b"2")]);
    let existing_set = SpriteSet::parse("Existing").expect("existing set");
    let err = repository
        .upload_pack(&existing_set, &nested_dup)
        .await
        .expect_err("nested case-insensitive duplicate stem must be rejected");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");
    let files: Vec<String> = std::fs::read_dir(&existing_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, vec!["keep.png".to_string()]);
}

#[tokio::test]
async fn sprite_pack_rejects_absolute_paths_and_backslash_traversal() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let repository = FileSpriteRepository::new(characters.clone());
    let set = SpriteSet::parse("Alice").expect("sprite set");

    for (idx, bad_path) in [
        "/joy.png",
        r"\joy.png",
        r"C:\joy.png",
        "C:/joy.png",
        r"sub\..\..\joy.png",
        "a/../joy.png",
        r"a\..\joy.png",
    ]
    .iter()
    .enumerate()
    {
        let archive = temp.path().join(format!("bad_path_{idx}.zip"));
        write_zip(&archive, &[(bad_path, b"img")]);
        let err = repository
            .upload_pack(&set, &archive)
            .await
            .expect_err(&format!("unsafe sprite path {bad_path:?} must be rejected"));
        assert!(
            matches!(err, DomainError::InvalidData(_)),
            "{bad_path:?}: {err:?}"
        );
        assert!(!characters.join("Alice").exists());
    }
}

#[tokio::test]
async fn sprite_pack_rejects_archives_exceeding_max_entries() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let repository = FileSpriteRepository::new(characters.clone());
    let set = SpriteSet::parse("Alice").expect("sprite set");

    let archive = temp.path().join("too_many.zip");
    {
        let file = File::create(&archive).expect("create zip");
        let mut writer = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for i in 0..1001usize {
            writer
                .start_file(format!("s{i:04}.png"), opts)
                .expect("start entry");
            writer.write_all(b"x").expect("write entry");
        }
        writer.finish().expect("finish zip");
    }

    let err = repository
        .upload_pack(&set, &archive)
        .await
        .expect_err(">1000 entries must be rejected");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("<= 1000"),
        "{err:?}"
    );
    assert!(!characters.join("Alice").exists());
}

#[tokio::test]
async fn sprite_pack_empty_or_non_image_archive_does_not_create_destination() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let repository = FileSpriteRepository::new(characters.clone());
    let set = SpriteSet::parse("EmptyChar").expect("sprite set");

    let empty_zip = temp.path().join("empty.zip");
    write_zip(&empty_zip, &[]);
    assert_eq!(
        repository
            .upload_pack(&set, &empty_zip)
            .await
            .expect("empty pack"),
        0
    );
    assert!(!characters.join("EmptyChar").exists());

    let ignored_zip = temp.path().join("ignored.zip");
    write_zip(
        &ignored_zip,
        &[
            ("readme.txt", b"text"),
            ("__MACOSX/._joy.png", b"mac"),
            (".DS_Store", b"ds"),
            ("._sad.png", b"appledouble"),
        ],
    );
    assert_eq!(
        repository
            .upload_pack(&set, &ignored_zip)
            .await
            .expect("non-image pack"),
        0
    );
    assert!(!characters.join("EmptyChar").exists());
}

#[tokio::test]
async fn sprite_pack_corrupt_second_entry_leaves_zero_temp_or_target_leftovers() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let set_dir = characters.join("Alice");
    std::fs::create_dir_all(&set_dir).expect("create set dir");
    std::fs::write(set_dir.join("existing.png"), b"original").expect("write existing");

    let archive = temp.path().join("corrupt_second.zip");
    // Use low-compressibility payload (ratio ~1 <= 100) so `beta.png` passes `validate_archive`
    // and fails during `io::copy` AFTER `alpha.png` has already been staged to a temp file.
    let second_payload: Vec<u8> = (0..1024u32)
        .map(|i| ((i.wrapping_mul(73).wrapping_add(19)) ^ (i >> 2)) as u8)
        .collect();
    write_zip(
        &archive,
        &[("alpha.png", b"valid-first"), ("beta.png", &second_payload)],
    );

    // Corrupt compressed stream bytes of the second entry (`beta.png`).
    let mut raw = std::fs::read(&archive).expect("read archive");
    let second_local = raw[4..]
        .windows(4)
        .position(|w| w == [0x50, 0x4B, 0x03, 0x04])
        .expect("second local file header")
        + 4;
    let name_len = u16::from_le_bytes([raw[second_local + 26], raw[second_local + 27]]) as usize;
    let extra_len = u16::from_le_bytes([raw[second_local + 28], raw[second_local + 29]]) as usize;
    let data_offset = second_local + 30 + name_len + extra_len;
    for byte in &mut raw[data_offset..data_offset + 8] {
        *byte ^= 0xFF;
    }
    std::fs::write(&archive, &raw).expect("write corrupted archive");

    let repository = FileSpriteRepository::new(characters.clone());
    let set = SpriteSet::parse("Alice").expect("sprite set");
    let err = repository
        .upload_pack(&set, &archive)
        .await
        .expect_err("corrupt 2nd entry must fail extraction");
    assert!(
        matches!(err, DomainError::InvalidData(_))
            && err
                .to_string()
                .contains("Failed to extract sprite 'beta.png'"),
        "{err:?}"
    );

    // TempFiles::drop must remove staged temp files for both entries; neither alpha nor beta written.
    let remaining: Vec<String> = std::fs::read_dir(&set_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(remaining, vec!["existing.png".to_string()]);
    assert_eq!(
        std::fs::read(set_dir.join("existing.png")).unwrap(),
        b"original"
    );
}

#[tokio::test]
async fn sprite_pack_rejects_spoofed_uncompressed_size_header_without_leftovers() {
    use std::io::Cursor;

    let temp = tempfile::tempdir().expect("create temp dir");
    let characters = temp.path().join("characters");
    let repository = FileSpriteRepository::new(characters.clone());
    let set = SpriteSet::parse("Alice").expect("sprite set");

    let payload = vec![0u8; 17 * 1024 * 1024]; // 17 MiB > MAX_SINGLE_FILE_BYTES (16 MiB)
    let mut buf = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut buf);
        writer
            .start_file(
                "bomb.png",
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            )
            .expect("start bomb entry");
        writer.write_all(&payload).expect("write 17 MiB zeros");
        writer.finish().expect("finish zip");
    }
    let mut raw = buf.into_inner();
    let cd_pos = raw
        .windows(4)
        .position(|w| w == [0x50, 0x4B, 0x01, 0x02])
        .expect("central directory header");
    let spoofed = 100u32.to_le_bytes();
    raw[22..26].copy_from_slice(&spoofed);
    raw[cd_pos + 24..cd_pos + 28].copy_from_slice(&spoofed);

    let archive = temp.path().join("spoofed_bomb.zip");
    std::fs::write(&archive, &raw).expect("write spoofed zip");

    let err = repository
        .upload_pack(&set, &archive)
        .await
        .expect_err("spoofed 17 MiB DEFLATE bomb must be rejected");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    let dest = characters.join("Alice");
    if dest.exists() {
        assert!(
            std::fs::read_dir(&dest).unwrap().next().is_none(),
            "failed spoofed extraction must leave zero temp or target files"
        );
    }
}
