use std::path::{Path, PathBuf};

use chrono::Utc;
use serde_json::{Value, json};
use tokio::fs as tokio_fs;

use super::*;
use tt_domain::models::skill::{
    DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS, SkillFileKind, SkillImportConflictKind,
    SkillImportInput, SkillInlineFile, SkillInstallAction, SkillInstallConflictStrategy,
    SkillInstallRequest, SkillMoveRequest, SkillReadRequest, SkillScope, SkillScopeFilter,
    SkillScopeRetargetRequest, SkillWriteRequest,
};
use tt_ports::repositories::skill_repository::SkillRepository;
use tt_ports::workspace_fs::WorkspaceEntryKind;

fn test_repository(root: &Path) -> FileSkillRepository {
    FileSkillRepository::new(root.to_path_buf(), root.join("builtin"))
}

#[cfg(unix)]
fn set_dir_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = std::fs::metadata(path)
        .unwrap_or_else(|error| panic!("read permissions for '{}': {}", path.display(), error))
        .permissions();
    permissions.set_mode(mode);
    std::fs::set_permissions(path, permissions)
        .unwrap_or_else(|error| panic!("set permissions for '{}': {}", path.display(), error));
}

fn global_scope() -> SkillScope {
    SkillScope::Global
}

fn global_filter() -> SkillScopeFilter {
    SkillScopeFilter::Global
}

fn profile_scope(id: &str) -> SkillScope {
    SkillScope::Profile {
        profile_id: id.to_string(),
    }
}

fn profile_filter(id: &str) -> SkillScopeFilter {
    SkillScopeFilter::Profile {
        profile_id: id.to_string(),
    }
}

fn preset_scope(api_id: &str, name: &str) -> SkillScope {
    SkillScope::Preset {
        api_id: api_id.to_string(),
        name: name.to_string(),
    }
}

fn preset_filter(api_id: &str, name: &str) -> SkillScopeFilter {
    SkillScopeFilter::Preset {
        api_id: api_id.to_string(),
        name: name.to_string(),
    }
}

fn character_scope(id: &str) -> SkillScope {
    SkillScope::Character {
        character_id: id.to_string(),
    }
}

fn character_filter(id: &str) -> SkillScopeFilter {
    SkillScopeFilter::Character {
        character_id: id.to_string(),
    }
}

fn inline_skill(name: &str, extra_files: Vec<(&str, &str)>) -> SkillImportInput {
    inline_skill_with_source(name, extra_files, json!({"kind": "test"}))
}

fn inline_skill_with_source(
    name: &str,
    extra_files: Vec<(&str, &str)>,
    source: Value,
) -> SkillImportInput {
    let mut files = vec![SkillInlineFile {
        path: "SKILL.md".to_string(),
        encoding: "utf8".to_string(),
        content: format!(
            "---\nname: {name}\ndescription: Use for testing Skill imports.\nmetadata:\n  tags:\n    - tests\n---\n\n# Test\n"
        ),
        media_type: None,
        size_bytes: None,
        sha256: None,
    }];
    files.extend(
        extra_files
            .into_iter()
            .map(|(path, content)| SkillInlineFile {
                path: path.to_string(),
                encoding: "utf8".to_string(),
                content: content.to_string(),
                media_type: None,
                size_bytes: None,
                sha256: None,
            }),
    );
    SkillImportInput::InlineFiles { files, source }
}

#[tokio::test]
async fn installs_inline_skill_and_reads_file() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    let result = repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "hello")]),
            conflict_strategy: None,
        })
        .await
        .expect("install skill");

    assert_eq!(result.action, SkillInstallAction::Installed);
    let listed = repository
        .list_skills(global_filter())
        .await
        .expect("list skills");
    assert_eq!(listed[0].name, "test-skill");
    assert_eq!(listed[0].tags, vec!["tests"]);
    let files = repository
        .list_skill_files(global_scope(), "test-skill")
        .await
        .expect("list skill files");
    assert_eq!(
        files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        vec!["SKILL.md", "references/a.md"]
    );
    assert_eq!(files[1].kind, SkillFileKind::Text);

    let read = repository
        .read_skill_file(SkillReadRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "references/a.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read skill file");
    assert_eq!(read.content, "hello");
    assert_eq!(read.chars, 5);
    assert_eq!(read.words, 1);
    assert_eq!(read.total_chars, 5);
    assert_eq!(read.total_words, 1);
    assert_eq!(read.resource_ref, "skills/test-skill/references/a.md");
}

#[tokio::test]
async fn raw_files_preserve_bytes_directories_and_current_installed_content() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    let mut input = inline_skill("test-skill", vec![("references/a.md", "{{char}}")]);
    let SkillImportInput::InlineFiles { files, .. } = &mut input else {
        unreachable!()
    };
    files.push(SkillInlineFile {
        path: "binary.bin".into(),
        encoding: "base64".into(),
        content: "/wA=".into(),
        media_type: None,
        size_bytes: None,
        sha256: None,
    });
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input,
            conflict_strategy: None,
        })
        .await
        .unwrap();
    let installed = repository
        .installed_skill_root(&global_scope(), "test-skill")
        .await
        .unwrap();
    tokio_fs::create_dir(installed.join("empty")).await.unwrap();

    let entries = repository
        .read_skill_dir(&global_scope(), "test-skill", None, 4)
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.metadata.kind))
            .collect::<Vec<_>>(),
        vec![
            ("SKILL.md", WorkspaceEntryKind::File),
            ("binary.bin", WorkspaceEntryKind::File),
            ("empty", WorkspaceEntryKind::Directory),
            ("references", WorkspaceEntryKind::Directory),
        ],
    );
    assert!(
        repository
            .read_skill_dir(&global_scope(), "test-skill", None, 3)
            .await
            .is_err()
    );
    let binary = WorkspacePath::parse("binary.bin").unwrap();
    assert_eq!(
        repository
            .read_skill_bytes(&global_scope(), "test-skill", &binary, 2)
            .await
            .unwrap(),
        [255, 0],
    );
    assert!(
        repository
            .read_skill_bytes(&global_scope(), "test-skill", &binary, 1)
            .await
            .is_err()
    );
    assert_eq!(
        repository
            .skill_metadata(&global_scope(), "test-skill", Some(&binary))
            .await
            .unwrap()
            .bytes,
        2,
    );
    let empty = WorkspacePath::parse("empty").unwrap();
    assert!(
        repository
            .read_skill_dir(&global_scope(), "test-skill", Some(&empty), 0)
            .await
            .unwrap()
            .is_empty()
    );
    let text = WorkspacePath::parse("references/a.md").unwrap();
    assert_eq!(
        repository
            .read_skill_bytes(&global_scope(), "test-skill", &text, 8)
            .await
            .unwrap(),
        b"{{char}}",
    );
    repository
        .write_skill_file(SkillWriteRequest {
            scope: global_scope(),
            name: "test-skill".into(),
            path: text.as_str().into(),
            content: "updated".into(),
            expected_sha256: None,
        })
        .await
        .unwrap();
    assert_eq!(
        repository
            .read_skill_bytes(&global_scope(), "test-skill", &text, 8)
            .await
            .unwrap(),
        b"updated",
    );
    repository
        .delete_skill(global_scope(), "test-skill")
        .await
        .unwrap();
    // A leftover directory is not an installed package without its index entry.
    tokio_fs::create_dir_all(installed.join("references"))
        .await
        .unwrap();
    tokio_fs::write(installed.join(text.as_str()), "orphan")
        .await
        .unwrap();
    assert!(matches!(
        repository
            .read_skill_bytes(&global_scope(), "test-skill", &text, 8)
            .await,
        Err(DomainError::NotFound(_))
    ));
}

#[tokio::test]
async fn discovers_nested_skill_collections_in_directories_and_archives() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let source_root = temp.path().join("source");
    for (path, content) in [
        ("one/SKILL.md", "---\nname: one\ndescription: Test.\n---\n"),
        (
            "one/examples/SKILL.md",
            "---\nname: not-a-package\ndescription: Example.\n---\n",
        ),
        ("nested/bad/SKILL.md", "invalid frontmatter"),
        (
            "nested/deep/two/SKILL.md",
            "---\nname: two\ndescription: Test.\n---\n",
        ),
    ] {
        let file = source_root.join(path);
        tokio_fs::create_dir_all(file.parent().expect("fixture parent"))
            .await
            .expect("create skill root");
        tokio_fs::write(file, content)
            .await
            .expect("write SKILL.md");
    }

    let repository_root = temp.path().join("repository");
    let repository = test_repository(&repository_root);
    let picked = repository_root.join("picked");
    repository
        .copy_import_directory(&source_root, &picked)
        .await
        .expect("copy picked directory");
    let directory_inputs = repository
        .discover_imports(SkillImportInput::Directory {
            path: picked.to_string_lossy().into_owned(),
            skill_root: None,
            source: json!({"kind": "test"}),
        })
        .await
        .expect("discover directory skills");
    assert_eq!(directory_inputs.len(), 3);
    for input in &directory_inputs {
        let invalid = matches!(input, SkillImportInput::Directory { skill_root: Some(root), .. } if root == "nested/bad");
        let preview = repository
            .preview_import(input.clone(), global_scope())
            .await;
        assert_eq!(preview.is_err(), invalid, "{input:?}");
    }
    let archive_path = repository_root.join("skills.zip");
    tokio_fs::write(
        &archive_path,
        archive::export_skill_dir(&source_root).expect("build collection archive"),
    )
    .await
    .expect("write collection archive");
    let archive_inputs = repository
        .discover_imports(SkillImportInput::ArchiveFile {
            path: archive_path.to_string_lossy().into_owned(),
            skill_root: None,
            source: json!({"kind": "test"}),
        })
        .await
        .expect("discover archive skills");
    assert_eq!(archive_inputs.len(), 3);
    // Preview and install must use the retained extraction, not reopen the ZIP.
    tokio_fs::remove_file(&archive_path)
        .await
        .expect("remove source archive");

    let mut names = std::collections::BTreeSet::new();
    for input in &archive_inputs {
        let preview = repository
            .preview_import(input.clone(), global_scope())
            .await;
        if matches!(input, SkillImportInput::ArchiveFile { skill_root: Some(root), .. } if root == "nested/bad")
        {
            assert!(preview.is_err());
            continue;
        }
        preview.expect("preview from shared extraction");
        let installed = repository
            .install_import(SkillInstallRequest {
                input: input.clone(),
                target_scope: global_scope(),
                conflict_strategy: None,
            })
            .await
            .expect("install from shared extraction");
        names.insert(installed.name);
    }
    assert_eq!(names, ["one", "two"].map(str::to_string).into());

    repository
        .discard_import_archive(&archive_path.to_string_lossy())
        .await
        .expect("discard archive");
    assert!(
        tokio_fs::read_dir(repository.staging_root())
            .await
            .expect("read staging")
            .next_entry()
            .await
            .expect("read staging entry")
            .is_none()
    );
}

#[tokio::test]
async fn large_skill_reads_return_a_line_preview() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    let long_content = "a".repeat(120_000);
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/long.md", &long_content)]),
            conflict_strategy: None,
        })
        .await
        .expect("install skill");

    let default_read = repository
        .read_skill_file(SkillReadRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "references/long.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read default range");
    assert_eq!(default_read.chars, DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS);
    assert!(default_read.truncated);
    assert!(default_read.line_truncated);
    assert_eq!(default_read.start_line, 1);
    assert_eq!(default_read.end_line, 1);

    let profile_sized_read = repository
        .read_skill_file(SkillReadRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "references/long.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: 100_000,
        })
        .await
        .expect("read profile-sized range");
    assert_eq!(profile_sized_read.chars, 100_000);
    assert!(profile_sized_read.truncated);
    assert!(profile_sized_read.line_truncated);
}

#[tokio::test]
async fn write_skill_file_rejects_stale_expected_hash() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "hello")]),
            conflict_strategy: None,
        })
        .await
        .expect("install skill");

    let error = repository
        .write_skill_file(SkillWriteRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "references/a.md".to_string(),
            content: "hello updated".to_string(),
            expected_sha256: Some("stale".to_string()),
        })
        .await
        .expect_err("stale hash should fail");
    assert!(error.to_string().contains("Skill file changed on disk"));

    let read = repository
        .read_skill_file(SkillReadRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "references/a.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read after rejected write");
    assert_eq!(read.content, "hello");
}

#[tokio::test]
async fn write_skill_file_rejects_skill_rename() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![]),
            conflict_strategy: None,
        })
        .await
        .expect("install skill");

    let error = repository
        .write_skill_file(SkillWriteRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "SKILL.md".to_string(),
            content: "---\nname: other-skill\ndescription: Different name.\n---\n".to_string(),
            expected_sha256: None,
        })
        .await
        .expect_err("renaming through write should fail");
    assert!(error.to_string().contains("cannot rename"));

    let read = repository
        .read_skill_file(SkillReadRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "SKILL.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read after rejected rename");
    assert!(read.content.contains("name: test-skill"));
}

#[tokio::test]
async fn requires_explicit_replace_on_conflict() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "one")]),
            conflict_strategy: None,
        })
        .await
        .expect("install initial");

    let error = repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "two")]),
            conflict_strategy: None,
        })
        .await
        .expect_err("conflict should fail");
    assert!(error.to_string().contains("conflict_strategy is required"));

    let replaced = repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "two")]),
            conflict_strategy: Some(SkillInstallConflictStrategy::Replace),
        })
        .await
        .expect("replace skill");
    assert_eq!(replaced.action, SkillInstallAction::Replaced);
}

#[tokio::test]
async fn allows_same_skill_name_in_different_scopes() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "global")]),
            conflict_strategy: None,
        })
        .await
        .expect("install global skill");
    repository
        .install_import(SkillInstallRequest {
            target_scope: profile_scope("writer"),
            input: inline_skill("test-skill", vec![("references/a.md", "profile")]),
            conflict_strategy: None,
        })
        .await
        .expect("install profile skill");

    let global = repository
        .read_skill_file(SkillReadRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "references/a.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read global skill");
    let profile = repository
        .read_skill_file(SkillReadRequest {
            scope: profile_scope("writer"),
            name: "test-skill".to_string(),
            path: "references/a.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read profile skill");

    assert_eq!(global.content, "global");
    assert_eq!(profile.content, "profile");
    assert_eq!(
        repository
            .list_skills(global_filter())
            .await
            .expect("global")
            .len(),
        1
    );
    assert_eq!(
        repository
            .list_skills(profile_filter("writer"))
            .await
            .expect("profile")
            .len(),
        1
    );
    assert_eq!(
        repository
            .list_skills(SkillScopeFilter::All)
            .await
            .expect("all")
            .len(),
        2
    );
}

#[tokio::test]
async fn moves_skill_between_scopes() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "moved")]),
            conflict_strategy: None,
        })
        .await
        .expect("install global skill");

    let moved = repository
        .move_skill(SkillMoveRequest {
            name: "test-skill".to_string(),
            from_scope: global_scope(),
            to_scope: profile_scope("writer"),
            conflict_strategy: None,
        })
        .await
        .expect("move skill");

    assert_eq!(moved.action, SkillInstallAction::Installed);
    assert!(
        repository
            .list_skills(global_filter())
            .await
            .expect("global")
            .is_empty()
    );
    assert_eq!(
        repository
            .list_skills(profile_filter("writer"))
            .await
            .expect("profile")[0]
            .name,
        "test-skill"
    );
    let read = repository
        .read_skill_file(SkillReadRequest {
            scope: profile_scope("writer"),
            name: "test-skill".to_string(),
            path: "references/a.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read moved skill");
    assert_eq!(read.content, "moved");
}

#[tokio::test]
async fn move_skill_recovers_matching_orphan_target() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    for scope in [preset_scope("openai", "Writer"), global_scope()] {
        repository
            .install_import(SkillInstallRequest {
                target_scope: scope,
                input: inline_skill("test-skill", vec![("references/a.md", "same")]),
                conflict_strategy: None,
            })
            .await
            .expect("install skill");
    }
    let mut index = repository.load_index().await.expect("load index");
    index.skills.retain(|skill| skill.scope != global_scope());
    repository.save_index(&index).await.expect("orphan target");

    let moved = repository
        .move_skill(SkillMoveRequest {
            name: "test-skill".to_string(),
            from_scope: preset_scope("openai", "Writer"),
            to_scope: global_scope(),
            conflict_strategy: None,
        })
        .await
        .expect("recover matching target and move");

    assert_eq!(moved.action, SkillInstallAction::AlreadyInstalled);
    assert!(
        repository
            .list_skills(preset_filter("openai", "Writer"))
            .await
            .expect("preset")
            .is_empty()
    );
    assert_eq!(
        repository
            .list_skills(global_filter())
            .await
            .expect("global")
            .len(),
        1
    );
}

#[tokio::test]
async fn move_skill_recovers_different_orphan_as_explicit_conflict() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: preset_scope("openai", "Writer"),
            input: inline_skill("test-skill", vec![("references/a.md", "source")]),
            conflict_strategy: None,
        })
        .await
        .expect("install source");
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "target")]),
            conflict_strategy: None,
        })
        .await
        .expect("install target");
    let mut index = repository.load_index().await.expect("load index");
    index.skills.retain(|skill| skill.scope != global_scope());
    repository.save_index(&index).await.expect("orphan target");

    let error = repository
        .move_skill(SkillMoveRequest {
            name: "test-skill".to_string(),
            from_scope: preset_scope("openai", "Writer"),
            to_scope: global_scope(),
            conflict_strategy: None,
        })
        .await
        .expect_err("different content still requires a decision");
    assert!(error.to_string().contains("conflict_strategy is required"));
    assert_eq!(
        repository
            .list_skills(global_filter())
            .await
            .expect("recovered global target")
            .len(),
        1
    );

    let moved = repository
        .move_skill(SkillMoveRequest {
            name: "test-skill".to_string(),
            from_scope: preset_scope("openai", "Writer"),
            to_scope: global_scope(),
            conflict_strategy: Some(SkillInstallConflictStrategy::Replace),
        })
        .await
        .expect("replace recovered target");
    assert_eq!(moved.action, SkillInstallAction::Replaced);
}

#[cfg(unix)]
#[tokio::test]
async fn move_skill_succeeds_when_source_cleanup_fails_after_commit() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![]),
            conflict_strategy: None,
        })
        .await
        .expect("install skill");
    let source_scope_root = repository
        .installed_scope_root(&global_scope())
        .expect("global root");

    set_dir_mode(&source_scope_root, 0o555);
    let moved = repository
        .move_skill(SkillMoveRequest {
            name: "test-skill".to_string(),
            from_scope: global_scope(),
            to_scope: profile_scope("writer"),
            conflict_strategy: None,
        })
        .await
        .expect("cleanup failure must not hide committed move");
    set_dir_mode(&source_scope_root, 0o755);

    assert_eq!(moved.action, SkillInstallAction::Installed);
    assert!(
        repository
            .list_skills(global_filter())
            .await
            .expect("global")
            .is_empty()
    );
    assert_eq!(
        repository
            .list_skills(profile_filter("writer"))
            .await
            .expect("profile")
            .len(),
        1
    );
    assert!(source_scope_root.join("test-skill").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn install_rolls_back_target_when_index_save_fails() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .list_skills(global_filter())
        .await
        .expect("initialize index");

    set_dir_mode(&temp.path().join("index"), 0o555);
    let error = repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "hello")]),
            conflict_strategy: None,
        })
        .await
        .expect_err("index save should fail");
    set_dir_mode(&temp.path().join("index"), 0o755);

    assert!(
        error
            .to_string()
            .contains("Failed to write temporary Skill index")
    );
    assert!(
        repository
            .list_skills(global_filter())
            .await
            .expect("list")
            .is_empty()
    );
    assert!(
        !repository
            .installed_scope_root(&global_scope())
            .expect("global root")
            .join("test-skill")
            .exists()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn move_replace_rolls_back_target_when_index_save_fails() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "source")]),
            conflict_strategy: None,
        })
        .await
        .expect("install source skill");
    repository
        .install_import(SkillInstallRequest {
            target_scope: profile_scope("writer"),
            input: inline_skill("test-skill", vec![("references/a.md", "target")]),
            conflict_strategy: None,
        })
        .await
        .expect("install target skill");

    set_dir_mode(&temp.path().join("index"), 0o555);
    let error = repository
        .move_skill(SkillMoveRequest {
            name: "test-skill".to_string(),
            from_scope: global_scope(),
            to_scope: profile_scope("writer"),
            conflict_strategy: Some(SkillInstallConflictStrategy::Replace),
        })
        .await
        .expect_err("index save should fail");
    set_dir_mode(&temp.path().join("index"), 0o755);

    assert!(
        error
            .to_string()
            .contains("Failed to write temporary Skill index")
    );
    let source = repository
        .read_skill_file(SkillReadRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "references/a.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read source");
    let target = repository
        .read_skill_file(SkillReadRequest {
            scope: profile_scope("writer"),
            name: "test-skill".to_string(),
            path: "references/a.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read target");
    assert_eq!(source.content, "source");
    assert_eq!(target.content, "target");
}

#[tokio::test]
async fn retargets_preset_scope_and_source_refs() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: preset_scope("openai", "Old"),
            input: inline_skill_with_source(
                "preset-skill",
                vec![("references/a.md", "preset")],
                json!({"kind":"preset","id":"preset:openai:Old","label":"Old"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install preset skill");
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill_with_source(
                "global-linked",
                vec![],
                json!({"kind":"preset","id":"preset:openai:Old","label":"Old"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install globally linked skill");

    let result = repository
        .retarget_scope(SkillScopeRetargetRequest {
            from_scope: preset_scope("openai", "Old"),
            to_scope: preset_scope("openai", "New"),
        })
        .await
        .expect("retarget preset");

    assert_eq!(result.moved, 1);
    assert_eq!(result.merged, 0);
    assert_eq!(result.source_refs_updated, 2);
    assert!(
        repository
            .list_skills(preset_filter("openai", "Old"))
            .await
            .expect("old scope")
            .is_empty()
    );
    let preset_skills = repository
        .list_skills(preset_filter("openai", "New"))
        .await
        .expect("new scope");
    assert_eq!(preset_skills.len(), 1);
    assert_eq!(preset_skills[0].source_refs[0].id, "preset:openai:New");
    assert_eq!(preset_skills[0].source_refs[0].label, "New");

    let global_skills = repository
        .list_skills(global_filter())
        .await
        .expect("global");
    assert_eq!(global_skills.len(), 1);
    assert_eq!(global_skills[0].source_refs[0].id, "preset:openai:New");
    assert_eq!(global_skills[0].source_refs[0].label, "New");

    let deleted = repository
        .delete_skills_for_source("preset", "preset:openai:Old")
        .await
        .expect("delete old source");
    assert!(deleted.is_empty());

    let read = repository
        .read_skill_file(SkillReadRequest {
            scope: preset_scope("openai", "New"),
            name: "preset-skill".to_string(),
            path: "references/a.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect("read retargeted skill");
    assert_eq!(read.content, "preset");
}

#[tokio::test]
async fn retarget_recovers_matching_orphan_target() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    for scope in [preset_scope("openai", "Old"), preset_scope("openai", "New")] {
        repository
            .install_import(SkillInstallRequest {
                target_scope: scope,
                input: inline_skill("test-skill", vec![("references/a.md", "same")]),
                conflict_strategy: None,
            })
            .await
            .expect("install skill");
    }
    let mut index = repository.load_index().await.expect("load index");
    index
        .skills
        .retain(|skill| skill.scope != preset_scope("openai", "New"));
    repository.save_index(&index).await.expect("orphan target");

    let result = repository
        .retarget_scope(SkillScopeRetargetRequest {
            from_scope: preset_scope("openai", "Old"),
            to_scope: preset_scope("openai", "New"),
        })
        .await
        .expect("recover matching target and retarget");

    assert_eq!(result.moved, 0);
    assert_eq!(result.merged, 1);
    assert!(
        repository
            .list_skills(preset_filter("openai", "Old"))
            .await
            .expect("old scope")
            .is_empty()
    );
    assert_eq!(
        repository
            .list_skills(preset_filter("openai", "New"))
            .await
            .expect("new scope")
            .len(),
        1
    );
}

#[tokio::test]
async fn retarget_rejects_different_target_content() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: preset_scope("openai", "Old"),
            input: inline_skill_with_source(
                "test-skill",
                vec![("references/a.md", "old")],
                json!({"kind":"preset","id":"preset:openai:Old","label":"Old"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install old skill");
    repository
        .install_import(SkillInstallRequest {
            target_scope: preset_scope("openai", "New"),
            input: inline_skill_with_source(
                "test-skill",
                vec![("references/a.md", "new")],
                json!({"kind":"preset","id":"preset:openai:New","label":"New"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install new skill");

    let error = repository
        .retarget_scope(SkillScopeRetargetRequest {
            from_scope: preset_scope("openai", "Old"),
            to_scope: preset_scope("openai", "New"),
        })
        .await
        .expect_err("different target content must fail");
    assert!(
        error
            .to_string()
            .contains("already exists in target scope with different content")
    );
    assert_eq!(
        repository
            .list_skills(preset_filter("openai", "Old"))
            .await
            .expect("old scope")
            .len(),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn retarget_rolls_back_prepared_target_when_index_save_fails() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: preset_scope("openai", "Old"),
            input: inline_skill_with_source(
                "test-skill",
                vec![("references/a.md", "old")],
                json!({"kind":"preset","id":"preset:openai:Old","label":"Old"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install old skill");
    let old_root = repository
        .installed_scope_root(&preset_scope("openai", "Old"))
        .expect("old root")
        .join("test-skill");
    let new_root = repository
        .installed_scope_root(&preset_scope("openai", "New"))
        .expect("new root")
        .join("test-skill");

    set_dir_mode(&temp.path().join("index"), 0o555);
    let error = repository
        .retarget_scope(SkillScopeRetargetRequest {
            from_scope: preset_scope("openai", "Old"),
            to_scope: preset_scope("openai", "New"),
        })
        .await
        .expect_err("index save should fail");
    set_dir_mode(&temp.path().join("index"), 0o755);

    assert!(
        error
            .to_string()
            .contains("Failed to write temporary Skill index")
    );
    assert!(old_root.exists());
    assert!(!new_root.exists());
    assert_eq!(
        repository
            .list_skills(preset_filter("openai", "Old"))
            .await
            .expect("old scope")
            .len(),
        1
    );
    assert!(
        repository
            .list_skills(preset_filter("openai", "New"))
            .await
            .expect("new scope")
            .is_empty()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn retarget_succeeds_when_source_cleanup_fails_after_index_commit() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: preset_scope("openai", "Old"),
            input: inline_skill_with_source(
                "test-skill",
                vec![("references/a.md", "old")],
                json!({"kind":"preset","id":"preset:openai:Old","label":"Old"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install old skill");
    let old_scope_root = repository
        .installed_scope_root(&preset_scope("openai", "Old"))
        .expect("old root");

    set_dir_mode(&old_scope_root, 0o555);
    let result = repository
        .retarget_scope(SkillScopeRetargetRequest {
            from_scope: preset_scope("openai", "Old"),
            to_scope: preset_scope("openai", "New"),
        })
        .await
        .expect("cleanup failure must not hide committed retarget");
    set_dir_mode(&old_scope_root, 0o755);

    assert_eq!(result.moved, 1);
    assert!(
        repository
            .list_skills(preset_filter("openai", "Old"))
            .await
            .expect("old scope")
            .is_empty()
    );
    assert_eq!(
        repository
            .list_skills(preset_filter("openai", "New"))
            .await
            .expect("new scope")
            .len(),
        1
    );
}

#[tokio::test]
async fn retargets_character_scope() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: character_scope("Aurelia"),
            input: inline_skill_with_source(
                "character-skill",
                vec![],
                json!({"kind":"character","id":"character:Aurelia","label":"Aurelia"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install character skill");

    let result = repository
        .retarget_scope(SkillScopeRetargetRequest {
            from_scope: character_scope("Aurelia"),
            to_scope: character_scope("Aurelia_Renamed"),
        })
        .await
        .expect("retarget character");

    assert_eq!(result.moved, 1);
    assert_eq!(result.source_refs_updated, 1);
    assert!(
        repository
            .list_skills(character_filter("Aurelia"))
            .await
            .expect("old character")
            .is_empty()
    );
    let listed = repository
        .list_skills(character_filter("Aurelia_Renamed"))
        .await
        .expect("new character");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].source_refs[0].id, "character:Aurelia_Renamed");
    assert_eq!(listed[0].source_refs[0].label, "Aurelia_Renamed");
}

#[tokio::test]
async fn deletes_skill_when_last_linked_source_is_deleted() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill_with_source(
                "test-skill",
                vec![],
                json!({"kind":"preset","id":"preset:openai:One","label":"One"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install skill");

    let deleted = repository
        .delete_skills_for_source("preset", "preset:openai:One")
        .await
        .expect("delete linked skills");
    assert_eq!(deleted, vec!["global/test-skill"]);
    assert!(
        repository
            .list_skills(global_filter())
            .await
            .expect("list")
            .is_empty()
    );
    assert!(
        !temp
            .path()
            .join("installed")
            .join("global")
            .join("test-skill")
            .exists()
    );
}

#[tokio::test]
async fn keeps_skill_until_all_linked_sources_are_deleted() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill_with_source(
                "test-skill",
                vec![],
                json!({"kind":"preset","id":"preset:openai:One","label":"One"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install first source");
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill_with_source(
                "test-skill",
                vec![],
                json!({"kind":"character","id":"character:Aurelia","label":"Aurelia"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("link same skill to second source");

    let deleted = repository
        .delete_skills_for_source("preset", "preset:openai:One")
        .await
        .expect("delete first source");
    assert!(deleted.is_empty());
    let listed = repository.list_skills(global_filter()).await.expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].source_refs.len(), 1);
    assert_eq!(listed[0].source_refs[0].id, "character:Aurelia");

    let deleted = repository
        .delete_skills_for_source("character", "character:Aurelia")
        .await
        .expect("delete second source");
    assert_eq!(deleted, vec!["global/test-skill"]);
    assert!(
        repository
            .list_skills(global_filter())
            .await
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn replacing_skill_drops_previous_source_links() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill_with_source(
                "test-skill",
                vec![("references/a.md", "one")],
                json!({"kind":"preset","id":"preset:openai:One","label":"One"}),
            ),
            conflict_strategy: None,
        })
        .await
        .expect("install first source");
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill_with_source(
                "test-skill",
                vec![("references/a.md", "two")],
                json!({"kind":"character","id":"character:Aurelia","label":"Aurelia"}),
            ),
            conflict_strategy: Some(SkillInstallConflictStrategy::Replace),
        })
        .await
        .expect("replace skill");

    let deleted = repository
        .delete_skills_for_source("preset", "preset:openai:One")
        .await
        .expect("delete old source");
    assert!(deleted.is_empty());
    let listed = repository.list_skills(global_filter()).await.expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].source_refs.len(), 1);
    assert_eq!(listed[0].source_refs[0].id, "character:Aurelia");
}

#[tokio::test]
async fn rejects_invalid_sidecar_schema() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    let error = repository
        .preview_import(
            inline_skill(
                "test-skill",
                vec![(
                    "agents/tauritavern.json",
                    r#"{"version":1,"unexpected":true}"#,
                )],
            ),
            global_scope(),
        )
        .await
        .expect_err("invalid sidecar should fail");
    assert!(
        error
            .to_string()
            .contains("Invalid agents/tauritavern.json")
    );
}

#[tokio::test]
async fn exported_skill_archive_can_be_reimported() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path().join("export");
    let repository = test_repository(&root);
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "hello")]),
            conflict_strategy: None,
        })
        .await
        .expect("install skill");

    let exported = repository
        .export_skill(global_scope(), "test-skill")
        .await
        .expect("export skill");
    assert_eq!(exported.file_name, "test-skill.zip");
    let archive_path = root.join(&exported.file_name);
    tokio_fs::write(&archive_path, exported.bytes)
        .await
        .expect("write archive");

    let second_root = temp.path().join("reimport");
    let second_repository = test_repository(&second_root);
    let preview = second_repository
        .preview_import(
            SkillImportInput::ArchiveFile {
                path: archive_path.to_string_lossy().to_string(),
                skill_root: None,
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect("preview exported archive");
    assert_eq!(preview.skill.name, "test-skill");
    assert_eq!(preview.conflict.kind, SkillImportConflictKind::New);
}

#[tokio::test]
async fn migrates_v1_unscoped_index_to_global_scope() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let skill_root = temp.path().join("installed").join("legacy-skill");
    tokio_fs::create_dir_all(&skill_root)
        .await
        .expect("create legacy skill");
    tokio_fs::write(
        skill_root.join("SKILL.md"),
        "---\nname: legacy-skill\ndescription: Legacy Skill.\n---\n\n# Legacy\n",
    )
    .await
    .expect("write legacy skill");
    tokio_fs::create_dir_all(temp.path().join("index"))
        .await
        .expect("create index dir");
    tokio_fs::write(
        temp.path().join("index").join("skills.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "skills": [{
                "name": "legacy-skill",
                "description": "Legacy Skill.",
                "installedHash": "legacy-hash",
                "fileCount": 1,
                "totalBytes": 1,
                "hasScripts": false,
                "hasBinary": false,
                "installedAt": Utc::now().to_rfc3339(),
                "sourceRefs": [],
            }],
        }))
        .expect("serialize v1 index"),
    )
    .await
    .expect("write v1 index");

    let repository = test_repository(temp.path());
    let listed = repository
        .list_skills(global_filter())
        .await
        .expect("migrate index");

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].scope, global_scope());
    assert!(!temp.path().join("installed").join("legacy-skill").exists());
    assert!(
        temp.path()
            .join("installed")
            .join("global")
            .join("legacy-skill")
            .exists()
    );
}

#[tokio::test]
async fn migrate_v1_rolls_back_prepared_global_dirs_on_later_failure() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let first_root = temp.path().join("installed").join("legacy-one");
    tokio_fs::create_dir_all(&first_root)
        .await
        .expect("create first legacy skill");
    tokio_fs::write(
        first_root.join("SKILL.md"),
        "---\nname: legacy-one\ndescription: Legacy Skill.\n---\n\n# Legacy\n",
    )
    .await
    .expect("write first legacy skill");
    tokio_fs::create_dir_all(temp.path().join("index"))
        .await
        .expect("create index dir");
    tokio_fs::write(
        temp.path().join("index").join("skills.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "skills": [
                {
                    "name": "legacy-one",
                    "description": "Legacy Skill.",
                    "installedHash": "legacy-one-hash",
                    "fileCount": 1,
                    "totalBytes": 1,
                    "hasScripts": false,
                    "hasBinary": false,
                    "installedAt": Utc::now().to_rfc3339(),
                    "sourceRefs": [],
                },
                {
                    "name": "missing-legacy",
                    "description": "Missing Legacy Skill.",
                    "installedHash": "missing-hash",
                    "fileCount": 1,
                    "totalBytes": 1,
                    "hasScripts": false,
                    "hasBinary": false,
                    "installedAt": Utc::now().to_rfc3339(),
                    "sourceRefs": [],
                },
            ],
        }))
        .expect("serialize v1 index"),
    )
    .await
    .expect("write v1 index");

    let repository = test_repository(temp.path());
    let error = repository
        .list_skills(global_filter())
        .await
        .expect_err("missing second legacy directory should fail migration");

    assert!(
        error
            .to_string()
            .contains("Skill directory not found during v1 migration: missing-legacy")
    );
    assert!(temp.path().join("installed").join("legacy-one").exists());
    assert!(
        !temp
            .path()
            .join("installed")
            .join("global")
            .join("legacy-one")
            .exists()
    );
    let index_text = tokio_fs::read_to_string(temp.path().join("index").join("skills.json"))
        .await
        .expect("read index");
    assert!(index_text.contains("\"version\": 1"));
}

#[tokio::test]
async fn migrate_v1_accepts_previously_moved_global_dir() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let skill_root = temp
        .path()
        .join("installed")
        .join("global")
        .join("legacy-skill");
    tokio_fs::create_dir_all(&skill_root)
        .await
        .expect("create moved global skill");
    tokio_fs::write(
        skill_root.join("SKILL.md"),
        "---\nname: legacy-skill\ndescription: Legacy Skill.\n---\n\n# Legacy\n",
    )
    .await
    .expect("write moved global skill");
    tokio_fs::create_dir_all(temp.path().join("index"))
        .await
        .expect("create index dir");
    tokio_fs::write(
        temp.path().join("index").join("skills.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "skills": [{
                "name": "legacy-skill",
                "description": "Legacy Skill.",
                "installedHash": "legacy-hash",
                "fileCount": 1,
                "totalBytes": 1,
                "hasScripts": false,
                "hasBinary": false,
                "installedAt": Utc::now().to_rfc3339(),
                "sourceRefs": [],
            }],
        }))
        .expect("serialize v1 index"),
    )
    .await
    .expect("write v1 index");

    let repository = test_repository(temp.path());
    let listed = repository
        .list_skills(global_filter())
        .await
        .expect("finish partial migration");

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].scope, global_scope());
    assert!(!temp.path().join("installed").join("legacy-skill").exists());
    assert!(
        temp.path()
            .join("installed")
            .join("global")
            .join("legacy-skill")
            .exists()
    );
    let index_text = tokio_fs::read_to_string(temp.path().join("index").join("skills.json"))
        .await
        .expect("read migrated index");
    assert!(index_text.contains("\"version\": 2"));
}

#[tokio::test]
async fn migrate_v1_rejects_target_inside_legacy_source() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let skill_root = temp.path().join("installed").join("global");
    tokio_fs::create_dir_all(&skill_root)
        .await
        .expect("create legacy skill named global");
    tokio_fs::write(
        skill_root.join("SKILL.md"),
        "---\nname: global\ndescription: Legacy Skill.\n---\n\n# Legacy\n",
    )
    .await
    .expect("write legacy skill");
    tokio_fs::create_dir_all(temp.path().join("index"))
        .await
        .expect("create index dir");
    tokio_fs::write(
        temp.path().join("index").join("skills.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "skills": [{
                "name": "global",
                "description": "Legacy Skill.",
                "installedHash": "legacy-hash",
                "fileCount": 1,
                "totalBytes": 1,
                "hasScripts": false,
                "hasBinary": false,
                "installedAt": Utc::now().to_rfc3339(),
                "sourceRefs": [],
            }],
        }))
        .expect("serialize v1 index"),
    )
    .await
    .expect("write v1 index");

    let repository = test_repository(temp.path());
    let error = repository
        .list_skills(global_filter())
        .await
        .expect_err("nested migration target should fail fast");

    assert!(
        error
            .to_string()
            .contains("Skill target directory cannot be inside source directory")
    );
    assert!(
        !temp
            .path()
            .join("installed")
            .join("global")
            .join("global")
            .exists()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn read_rejects_symlink_escape_inside_installed_skill() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    repository
        .install_import(SkillInstallRequest {
            target_scope: global_scope(),
            input: inline_skill("test-skill", vec![("references/a.md", "hello")]),
            conflict_strategy: None,
        })
        .await
        .expect("install skill");

    let skill_root = temp
        .path()
        .join("installed")
        .join("global")
        .join("test-skill");
    let outside = temp.path().join("outside");
    tokio_fs::create_dir_all(&outside)
        .await
        .expect("create outside dir");
    tokio_fs::write(outside.join("a.md"), "outside")
        .await
        .expect("write outside file");
    tokio_fs::remove_dir_all(skill_root.join("references"))
        .await
        .expect("remove references dir");
    symlink(&outside, skill_root.join("references")).expect("create symlink");

    let error = repository
        .read_skill_file(SkillReadRequest {
            scope: global_scope(),
            name: "test-skill".to_string(),
            path: "references/a.md".to_string(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .expect_err("symlink escape should fail");
    assert!(error.to_string().contains("escapes installed directory"));

    let escaped = WorkspacePath::parse("references/a.md").unwrap();
    assert!(
        repository
            .skill_metadata(&global_scope(), "test-skill", Some(&escaped))
            .await
            .is_err()
    );
    assert!(
        repository
            .read_skill_dir(
                &global_scope(),
                "test-skill",
                Some(&WorkspacePath::parse("references").unwrap()),
                10,
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn bundled_skills_are_valid_packages() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let builtin_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../default/skills");
    let directory_count = std::fs::read_dir(&builtin_root)
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_dir())
        .count();
    let repository = FileSkillRepository::new(temp.path().to_path_buf(), builtin_root);
    let skills = repository
        .list_skills(SkillScopeFilter::Builtin)
        .await
        .unwrap();
    assert_eq!(skills.len(), directory_count);
    assert!(skills.iter().any(|skill| skill.name == "tt-docs"));
    assert!(
        skills
            .iter()
            .all(|skill| skill.scope == SkillScope::Builtin)
    );
    assert!(
        repository
            .list_skills(SkillScopeFilter::All)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn builtin_skills_reject_mutations_without_changing_files() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let builtin_root = temp.path().join("builtin");
    let skill_root = builtin_root.join("test-skill");
    tokio_fs::create_dir_all(&skill_root).await.unwrap();
    let content =
        "---\nname: test-skill\ndescription: Test built-in read-only behavior.\n---\n\n{{char}}\n";
    tokio_fs::write(skill_root.join("SKILL.md"), content)
        .await
        .unwrap();
    let repository = FileSkillRepository::new(temp.path().join("user"), builtin_root);
    let before = repository
        .list_skills(SkillScopeFilter::Builtin)
        .await
        .unwrap();
    assert!(
        repository
            .write_skill_file(SkillWriteRequest {
                scope: SkillScope::Builtin,
                name: "test-skill".into(),
                path: "SKILL.md".into(),
                content: "changed".into(),
                expected_sha256: None,
            })
            .await
            .is_err()
    );
    assert!(
        repository
            .delete_skill(SkillScope::Builtin, "test-skill")
            .await
            .is_err()
    );
    assert!(
        repository
            .install_import(SkillInstallRequest {
                target_scope: SkillScope::Builtin,
                input: inline_skill("test-skill", vec![]),
                conflict_strategy: Some(SkillInstallConflictStrategy::Replace),
            })
            .await
            .is_err()
    );
    let after = package::validate_skill_root(&skill_root, Value::Null)
        .unwrap()
        .entry;
    assert_eq!(before[0].installed_hash, after.installed_hash);
    let read = repository
        .read_skill_file(SkillReadRequest {
            scope: SkillScope::Builtin,
            name: "test-skill".into(),
            path: "SKILL.md".into(),
            start_line: None,
            line_count: None,
            max_output_chars: DEFAULT_SKILL_READ_FALLBACK_MAX_CHARS,
        })
        .await
        .unwrap();
    assert_eq!(read.content, content);
}

fn build_skill_zip_bytes(name: &str, extra_files: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    let skill_md =
        format!("---\nname: {name}\ndescription: Skill {name} description.\n---\n\n# {name}\n");
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer.start_file("SKILL.md", opts).expect("start SKILL.md");
        writer
            .write_all(skill_md.as_bytes())
            .expect("write SKILL.md");
        for (path, bytes) in extra_files {
            writer.start_file(*path, opts).expect("start extra file");
            writer.write_all(bytes).expect("write extra file");
        }
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

#[test]
fn paths_validation_enforces_skill_path_name_and_profile_scope_boundaries() {
    // normalize_skill_path boundaries.
    for invalid in [
        "",
        "   ",
        ".",
        "./.",
        "a\0b.md",
        "/abs.md",
        "\\abs.md",
        "C:rel.md",
        "c:/abs.md",
        r"D:\abs.md",
        "../escape.md",
        "a/../b.md",
        r"a\..\b.md",
        ".git/config",
        "sub/.git/HEAD",
        ".ssh/id_rsa",
        ".env",
        "sub/.env",
    ] {
        let err = paths::normalize_skill_path(invalid)
            .expect_err(&format!("normalize_skill_path should reject {invalid:?}"));
        assert!(
            matches!(err, DomainError::InvalidData(_)),
            "{invalid:?}: {err:?}"
        );
    }
    assert_eq!(
        paths::normalize_skill_path(r"references\nested\a.md").unwrap(),
        "references/nested/a.md"
    );
    assert_eq!(
        paths::normalize_skill_path("  ./references//./a.md  ").unwrap(),
        "references/a.md"
    );

    // validate_skill_name boundaries.
    let max_name = "a".repeat(128);
    let too_long_name = "a".repeat(129);
    assert_eq!(paths::validate_skill_name(&max_name).unwrap(), max_name);
    assert_eq!(
        paths::validate_skill_name("  my_skill-09  ").unwrap(),
        "my_skill-09"
    );
    for invalid in [
        "",
        "   ",
        ".",
        "..",
        &too_long_name,
        "UpperCase",
        "has space",
        "a/b",
        r"a\b",
        "a\0b",
        "技能",
    ] {
        let err = paths::validate_skill_name(invalid)
            .expect_err(&format!("validate_skill_name should reject {invalid:?}"));
        assert!(
            matches!(err, DomainError::InvalidData(_)),
            "{invalid:?}: {err:?}"
        );
    }

    // validate_profile_scope_id (via validate_skill_scope) boundaries.
    let max_profile = "p".repeat(128);
    let too_long_profile = "p".repeat(129);
    assert!(paths::validate_skill_scope(&profile_scope(&max_profile)).is_ok());
    assert!(paths::validate_skill_scope(&profile_scope("writer_01-a")).is_ok());
    for invalid in [
        "",
        "   ",
        "a\0b",
        &too_long_profile,
        "Writer",
        "a/b",
        r"a\b",
        "..",
        " writer ",
    ] {
        let err = paths::validate_skill_scope(&profile_scope(invalid))
            .expect_err(&format!("profile_id should reject {invalid:?}"));
        assert!(
            matches!(err, DomainError::InvalidData(_)),
            "{invalid:?}: {err:?}"
        );
    }
    assert!(paths::validate_skill_scope(&preset_scope("", "valid")).is_err());
    assert!(paths::validate_skill_scope(&preset_scope("openai", "bad\0name")).is_err());
    assert!(paths::validate_skill_scope(&character_scope("   ")).is_err());
    assert!(paths::validate_skill_scope(&character_scope("a\0b")).is_err());
}

#[tokio::test]
async fn archive_base64_validates_filename_base64_and_sha256_and_cleans_staging() {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    let zip_bytes = build_skill_zip_bytes("b64-skill", &[("references/a.md", b"hello")]);
    let encoded = BASE64_STANDARD.encode(&zip_bytes);
    let exact_sha = package::sha256_hex(&zip_bytes);

    let staging_is_empty = || {
        std::fs::read_dir(repository.staging_root())
            .expect("read staging")
            .next()
            .is_none()
    };

    // Valid ArchiveBase64 with uppercase/padded sha256 succeeds and cleans staging on drop.
    let preview = repository
        .preview_import(
            SkillImportInput::ArchiveBase64 {
                file_name: "b64-skill.zip".to_string(),
                content_base64: encoded.clone(),
                sha256: Some(format!("  {}  ", exact_sha.to_ascii_uppercase())),
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect("valid archive_base64 should preview");
    assert_eq!(preview.skill.name, "b64-skill");
    assert!(staging_is_empty());

    // Filename traversal / path separators / empty / dot names are rejected and staging is cleaned.
    for bad_name in [
        "../evil.zip",
        "sub/evil.zip",
        r"sub\evil.zip",
        ".",
        "..",
        "",
        "   ",
    ] {
        let err = repository
            .preview_import(
                SkillImportInput::ArchiveBase64 {
                    file_name: bad_name.to_string(),
                    content_base64: encoded.clone(),
                    sha256: None,
                    source: json!({"kind": "test"}),
                },
                global_scope(),
            )
            .await
            .expect_err(&format!("bad archive file_name {bad_name:?} must fail"));
        assert!(
            matches!(err, DomainError::InvalidData(_)),
            "{bad_name:?}: {err:?}"
        );
        assert!(
            staging_is_empty(),
            "staging must be clean after {bad_name:?}"
        );
    }

    // Invalid base64 is rejected and staging is cleaned.
    let err = repository
        .preview_import(
            SkillImportInput::ArchiveBase64 {
                file_name: "bad.zip".to_string(),
                content_base64: "!!!not-valid-base64!!!".to_string(),
                sha256: None,
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("invalid base64 must fail");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("Invalid base64"),
        "{err:?}"
    );
    assert!(staging_is_empty());

    // sha256 mismatch is rejected and staging is cleaned.
    let err = repository
        .preview_import(
            SkillImportInput::ArchiveBase64 {
                file_name: "mismatch.zip".to_string(),
                content_base64: encoded,
                sha256: Some("0".repeat(64)),
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("sha256 mismatch must fail");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("sha256 mismatch"),
        "{err:?}"
    );
    assert!(staging_is_empty());
}

#[tokio::test]
async fn inline_files_validates_encoding_size_and_sha256() {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(temp.path());
    let skill_md = "---\nname: inline-check\ndescription: Inline validation test.\n---\n";
    let skill_sha = package::sha256_hex(skill_md.as_bytes());

    // Empty files list rejected.
    let err = repository
        .preview_import(
            SkillImportInput::InlineFiles {
                files: vec![],
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("empty inline files must fail");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // > MAX_FILES rejected.
    let too_many_files = (0..=MAX_FILES)
        .map(|i| SkillInlineFile {
            path: format!("f_{i:04}.txt"),
            encoding: "utf8".to_string(),
            content: "x".to_string(),
            media_type: None,
            size_bytes: None,
            sha256: None,
        })
        .collect();
    let err = repository
        .preview_import(
            SkillImportInput::InlineFiles {
                files: too_many_files,
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("> MAX_FILES inline import must fail");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // Unsupported encoding rejected.
    let err = repository
        .preview_import(
            SkillImportInput::InlineFiles {
                files: vec![SkillInlineFile {
                    path: "SKILL.md".to_string(),
                    encoding: "latin1".to_string(),
                    content: skill_md.to_string(),
                    media_type: None,
                    size_bytes: None,
                    sha256: None,
                }],
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("unsupported encoding must fail");
    assert!(
        matches!(err, DomainError::InvalidData(_))
            && err
                .to_string()
                .contains("Unsupported Skill inline encoding"),
        "{err:?}"
    );

    // Invalid base64 encoding rejected.
    let err = repository
        .preview_import(
            SkillImportInput::InlineFiles {
                files: vec![SkillInlineFile {
                    path: "SKILL.md".to_string(),
                    encoding: "base64".to_string(),
                    content: "@@@bad-b64@@@".to_string(),
                    media_type: None,
                    size_bytes: None,
                    sha256: None,
                }],
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("invalid inline base64 must fail");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // size_bytes mismatch rejected.
    let err = repository
        .preview_import(
            SkillImportInput::InlineFiles {
                files: vec![SkillInlineFile {
                    path: "SKILL.md".to_string(),
                    encoding: "utf-8".to_string(),
                    content: skill_md.to_string(),
                    media_type: None,
                    size_bytes: Some(skill_md.len() as u64 + 1),
                    sha256: None,
                }],
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("size_bytes mismatch must fail");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("size mismatch"),
        "{err:?}"
    );

    // sha256 mismatch rejected.
    let err = repository
        .preview_import(
            SkillImportInput::InlineFiles {
                files: vec![SkillInlineFile {
                    path: "SKILL.md".to_string(),
                    encoding: "utf8".to_string(),
                    content: skill_md.to_string(),
                    media_type: None,
                    size_bytes: Some(skill_md.len() as u64),
                    sha256: Some("f".repeat(64)),
                }],
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("sha256 mismatch must fail");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("sha256 mismatch"),
        "{err:?}"
    );

    // Exact UTF-8 + base64 with matching size_bytes and uppercase trimmed sha256 succeeds.
    let bin_bytes = [0x00u8, 0xFF, 0x10, 0x20];
    let preview = repository
        .preview_import(
            SkillImportInput::InlineFiles {
                files: vec![
                    SkillInlineFile {
                        path: "SKILL.md".to_string(),
                        encoding: " UTF-8 ".to_string(),
                        content: skill_md.to_string(),
                        media_type: None,
                        size_bytes: Some(skill_md.len() as u64),
                        sha256: Some(format!(" {} ", skill_sha.to_ascii_uppercase())),
                    },
                    SkillInlineFile {
                        path: "assets/data.bin".to_string(),
                        encoding: "base64".to_string(),
                        content: BASE64_STANDARD.encode(bin_bytes),
                        media_type: None,
                        size_bytes: Some(bin_bytes.len() as u64),
                        sha256: Some(package::sha256_hex(&bin_bytes)),
                    },
                ],
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect("matching inline size and sha256 should succeed");
    assert_eq!(preview.skill.name, "inline-check");
    assert_eq!(preview.files.len(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn discovery_and_copy_reject_symlinks_along_path() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(&temp.path().join("repo"));

    let real_skill = temp.path().join("real_skill");
    tokio_fs::create_dir_all(real_skill.join("references"))
        .await
        .expect("create real skill");
    tokio_fs::write(
        real_skill.join("SKILL.md"),
        "---\nname: real-skill\ndescription: Real.\n---\n",
    )
    .await
    .expect("write SKILL.md");

    // 1. Discovery root itself is a symlink -> rejected.
    let linked_root = temp.path().join("linked_root");
    symlink(&real_skill, &linked_root).expect("create root symlink");
    let err = repository
        .discover_imports(SkillImportInput::Directory {
            path: linked_root.to_string_lossy().into_owned(),
            skill_root: None,
            source: json!({"kind": "test"}),
        })
        .await
        .expect_err("symlink discovery root must fail");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // 2. SKILL.md is a symlink -> rejected during discovery.
    let symlink_md_dir = temp.path().join("symlink_md_dir");
    tokio_fs::create_dir_all(&symlink_md_dir)
        .await
        .expect("create symlink_md_dir");
    symlink(real_skill.join("SKILL.md"), symlink_md_dir.join("SKILL.md"))
        .expect("create SKILL.md symlink");
    let err = repository
        .discover_imports(SkillImportInput::Directory {
            path: symlink_md_dir.to_string_lossy().into_owned(),
            skill_root: None,
            source: json!({"kind": "test"}),
        })
        .await
        .expect_err("symlink SKILL.md must fail discovery");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
        "{err:?}"
    );

    // 3. Symlinked subdirectory inside discovery root is not traversed (and rejected by preview).
    let wrapper_with_linked_child = temp.path().join("wrapper_linked_child");
    tokio_fs::create_dir_all(&wrapper_with_linked_child)
        .await
        .expect("create wrapper");
    symlink(&real_skill, wrapper_with_linked_child.join("linked_child"))
        .expect("create child dir symlink");
    let err = repository
        .discover_imports(SkillImportInput::Directory {
            path: wrapper_with_linked_child.to_string_lossy().into_owned(),
            skill_root: None,
            source: json!({"kind": "test"}),
        })
        .await
        .expect_err("discovery must not follow symlinked subdirectories");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    let err = repository
        .preview_import(
            SkillImportInput::Directory {
                path: wrapper_with_linked_child.to_string_lossy().into_owned(),
                skill_root: None,
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("preview must reject symlink candidate root");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
        "{err:?}"
    );

    let err = repository
        .preview_import(
            SkillImportInput::Directory {
                path: wrapper_with_linked_child.to_string_lossy().into_owned(),
                skill_root: Some("linked_child".to_string()),
                source: json!({"kind": "test"}),
            },
            global_scope(),
        )
        .await
        .expect_err("preview must reject explicit symlink skill_root");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // 4. Nested file symlink inside skill directory rejected during copy_import_directory & preview.
    let outside_secret = temp.path().join("secret.txt");
    tokio_fs::write(&outside_secret, "top-secret")
        .await
        .expect("write secret");
    let nested_file_symlink_skill = temp.path().join("nested_file_link");
    tokio_fs::create_dir_all(nested_file_symlink_skill.join("references"))
        .await
        .expect("create nested_file_link");
    tokio_fs::write(
        nested_file_symlink_skill.join("SKILL.md"),
        "---\nname: nested-link\ndescription: Nested symlink.\n---\n",
    )
    .await
    .expect("write SKILL.md");
    symlink(
        &outside_secret,
        nested_file_symlink_skill.join("references/leak.md"),
    )
    .expect("create nested file symlink");

    let copy_dest = temp.path().join("copied_file_link");
    let err = repository
        .copy_import_directory(&nested_file_symlink_skill, &copy_dest)
        .await
        .expect_err("copy_import_directory must reject nested file symlink");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
        "{err:?}"
    );
    assert!(!copy_dest.join("references/leak.md").exists());

    // 5. Nested directory symlink inside skill directory rejected during copy_import_directory.
    let outside_dir = temp.path().join("outside_dir");
    tokio_fs::create_dir_all(&outside_dir)
        .await
        .expect("create outside_dir");
    let nested_dir_symlink_skill = temp.path().join("nested_dir_link");
    tokio_fs::create_dir_all(nested_dir_symlink_skill.join("references"))
        .await
        .expect("create nested_dir_link");
    tokio_fs::write(
        nested_dir_symlink_skill.join("SKILL.md"),
        "---\nname: nested-dir-link\ndescription: Nested dir symlink.\n---\n",
    )
    .await
    .expect("write SKILL.md");
    symlink(
        &outside_dir,
        nested_dir_symlink_skill.join("references/escaped_dir"),
    )
    .expect("create nested dir symlink");

    let copy_dest2 = temp.path().join("copied_dir_link");
    let err = repository
        .copy_import_directory(&nested_dir_symlink_skill, &copy_dest2)
        .await
        .expect_err("copy_import_directory must reject nested dir symlink");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("symlink"),
        "{err:?}"
    );
}

#[tokio::test]
async fn discovered_archives_cache_evicts_oldest_and_deletes_temp_dir() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let repository = test_repository(&temp.path().join("repo"));
    let archives_dir = temp.path().join("archives");
    tokio_fs::create_dir_all(&archives_dir)
        .await
        .expect("create archives dir");

    let mut discovered_inputs = Vec::new();
    let mut first_staging_dir = None;

    for i in 0..17usize {
        let zip_path = archives_dir.join(format!("skill-{i:02}.zip"));
        let bytes = build_skill_zip_bytes(&format!("skill-{i:02}"), &[]);
        tokio_fs::write(&zip_path, bytes)
            .await
            .expect("write archive");
        let inputs = repository
            .discover_imports(SkillImportInput::ArchiveFile {
                path: zip_path.to_string_lossy().into_owned(),
                skill_root: None,
                source: json!({"kind": "test"}),
            })
            .await
            .expect("discover archive");
        assert_eq!(inputs.len(), 1);
        // Remove source zip immediately so subsequent previews can ONLY succeed from cache.
        tokio_fs::remove_file(&zip_path)
            .await
            .expect("remove source archive");
        discovered_inputs.push(inputs.into_iter().next().unwrap());

        if i == 0 {
            let entries: Vec<PathBuf> = std::fs::read_dir(repository.staging_root())
                .expect("read staging")
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(entries.len(), 1);
            first_staging_dir = Some(entries[0].clone());
        } else if i == 15 {
            let count = std::fs::read_dir(repository.staging_root())
                .expect("read staging")
                .count();
            assert_eq!(count, 16);
            assert!(first_staging_dir.as_ref().unwrap().exists());
        }
    }

    // Adding the 17th archive must evict the oldest entry (archive 0) and delete its staging dir.
    let evicted_dir = first_staging_dir.expect("captured first staging dir");
    assert!(
        !evicted_dir.exists(),
        "evicted archive temp dir '{}' must be deleted from disk",
        evicted_dir.display()
    );
    let staging_count = std::fs::read_dir(repository.staging_root())
        .expect("read staging after eviction")
        .count();
    assert_eq!(staging_count, 16);

    // Archive 0 was evicted and its source ZIP was removed -> preview must now fail.
    assert!(
        repository
            .preview_import(discovered_inputs[0].clone(), global_scope())
            .await
            .is_err(),
        "evicted archive 0 must no longer be cached"
    );

    // Archive 1 and archive 16 remain cached and preview cleanly despite source ZIP deletion.
    let preview_1 = repository
        .preview_import(discovered_inputs[1].clone(), global_scope())
        .await
        .expect("archive 1 should remain cached");
    assert_eq!(preview_1.skill.name, "skill-01");
    let preview_16 = repository
        .preview_import(discovered_inputs[16].clone(), global_scope())
        .await
        .expect("archive 16 should be cached");
    assert_eq!(preview_16.skill.name, "skill-16");
}

#[test]
fn manifest_validates_skill_md_size_symlink_yaml_and_crlf() {
    let temp = tempfile::tempdir().expect("create temp dir");

    // 1. Missing SKILL.md.
    let missing_dir = temp.path().join("missing");
    std::fs::create_dir_all(&missing_dir).unwrap();
    let err = manifest::read_skill_frontmatter(&missing_dir).expect_err("missing SKILL.md");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // 2. SKILL.md is a directory.
    let dir_md = temp.path().join("dir_md");
    std::fs::create_dir_all(dir_md.join("SKILL.md")).unwrap();
    let err = manifest::read_skill_frontmatter(&dir_md).expect_err("directory SKILL.md");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("must be a file"),
        "{err:?}"
    );

    // 3. SKILL.md exact 1 MiB limit succeeds; 1 MiB + 1 byte fails.
    let header = "---\nname: sized-skill\ndescription: Boundary test.\n---\n\n";
    let exact_dir = temp.path().join("exact_1mib");
    std::fs::create_dir_all(&exact_dir).unwrap();
    let mut exact_content = String::with_capacity(MAX_SKILL_MD_BYTES as usize);
    exact_content.push_str(header);
    exact_content.push_str(&"a".repeat(MAX_SKILL_MD_BYTES as usize - header.len()));
    assert_eq!(exact_content.len() as u64, MAX_SKILL_MD_BYTES);
    std::fs::write(exact_dir.join("SKILL.md"), &exact_content).unwrap();
    let parsed = manifest::read_skill_frontmatter(&exact_dir)
        .expect("exact MAX_SKILL_MD_BYTES SKILL.md should pass");
    assert_eq!(parsed.name, "sized-skill");

    let over_dir = temp.path().join("over_1mib");
    std::fs::create_dir_all(&over_dir).unwrap();
    exact_content.push('b');
    std::fs::write(over_dir.join("SKILL.md"), &exact_content).unwrap();
    let err =
        manifest::read_skill_frontmatter(&over_dir).expect_err("SKILL.md > 1 MiB must be rejected");
    assert!(
        matches!(err, DomainError::InvalidData(_))
            && err
                .to_string()
                .contains(&format!("<= {MAX_SKILL_MD_BYTES}")),
        "{err:?}"
    );

    // 4. Symlink SKILL.md and symlink sidecar rejected on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link_dir = temp.path().join("link_md");
        std::fs::create_dir_all(link_dir.join("agents")).unwrap();
        symlink(exact_dir.join("SKILL.md"), link_dir.join("SKILL.md")).unwrap();
        let err =
            manifest::read_skill_frontmatter(&link_dir).expect_err("symlink SKILL.md must fail");
        assert!(
            matches!(err, DomainError::InvalidData(_))
                && err.to_string().contains("cannot be a symlink"),
            "{err:?}"
        );

        let sidecar_target = temp.path().join("sidecar.json");
        std::fs::write(&sidecar_target, r#"{"version":1}"#).unwrap();
        symlink(&sidecar_target, link_dir.join("agents/tauritavern.json")).unwrap();
        let err = manifest::read_sidecar(&link_dir).expect_err("symlink sidecar must fail");
        assert!(
            matches!(err, DomainError::InvalidData(_))
                && err.to_string().contains("cannot be a symlink"),
            "{err:?}"
        );
    }

    // 5. Invalid YAML / frontmatter structure cases.
    for invalid in [
        "name: no-fence\ndescription: missing opening\n---\n",
        "---\nname: unclosed\ndescription: missing close\n",
        "---\nname: [broken yaml\ndescription: bad\n---\n",
        "---\ndescription: missing name\n---\n",
        "---\nname: missing-desc\n---\n",
        "---\nname: empty-desc\ndescription: \"   \"\n---\n",
    ] {
        let err = manifest::parse_skill_frontmatter(invalid)
            .expect_err(&format!("invalid frontmatter should fail: {invalid:?}"));
        assert!(
            matches!(err, DomainError::InvalidData(_)),
            "{invalid:?}: {err:?}"
        );
    }

    // 6. CRLF handling preserves all frontmatter fields.
    let crlf = "---\r\nname: crlf-skill\r\ndescription: Works on Windows CRLF.\r\nlicense: MIT\r\nmetadata:\r\n  author: Alice\r\n  version: 2.3.4\r\n  tags:\r\n    - alpha\r\n    - beta\r\n---\r\n\r\n# Body\r\n";
    let parsed_crlf = manifest::parse_skill_frontmatter(crlf).expect("CRLF frontmatter must parse");
    assert_eq!(parsed_crlf.name, "crlf-skill");
    assert_eq!(parsed_crlf.description, "Works on Windows CRLF.");
    assert_eq!(parsed_crlf.license.as_deref(), Some("MIT"));
    assert_eq!(parsed_crlf.author.as_deref(), Some("Alice"));
    assert_eq!(parsed_crlf.version.as_deref(), Some("2.3.4"));
    assert_eq!(parsed_crlf.tags, vec!["alpha", "beta"]);

    // 7. Sidecar unsupported version rejected.
    let bad_ver_dir = temp.path().join("bad_sidecar_ver");
    std::fs::create_dir_all(bad_ver_dir.join("agents")).unwrap();
    std::fs::write(
        bad_ver_dir.join("agents/tauritavern.json"),
        r#"{"version":99}"#,
    )
    .unwrap();
    let err = manifest::read_sidecar(&bad_ver_dir).expect_err("unsupported sidecar version");
    assert!(
        matches!(err, DomainError::InvalidData(_)) && err.to_string().contains("version 99"),
        "{err:?}"
    );
}

#[test]
fn atomic_replacement_restores_original_directory_from_backup_when_copy_fails_midway() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let installed_parent = temp.path().join("installed");
    let target = installed_parent.join("demo-skill");
    std::fs::create_dir_all(target.join("references")).unwrap();
    std::fs::write(target.join("SKILL.md"), "original-v1").unwrap();
    std::fs::write(target.join("references/keep.md"), "precious-data").unwrap();

    // Source contains valid files alongside a forbidden `.env` entry inside a subdir so
    // `copy_dir_contents` partially writes into `target` and then fails mid-way.
    let bad_source = temp.path().join("bad_source");
    std::fs::create_dir_all(bad_source.join("nested")).unwrap();
    std::fs::write(bad_source.join("SKILL.md"), "partial-v2").unwrap();
    std::fs::write(bad_source.join("a_partial.md"), "should-not-survive").unwrap();
    std::fs::write(bad_source.join("nested/ok.md"), "nested-partial").unwrap();
    std::fs::write(bad_source.join("nested/.env"), "SECRET=1").unwrap();

    let err = fs_ops::prepare_skill_dir_replacement(&bad_source, &target, "demo-skill")
        .err()
        .expect("mid-copy failure must return error");
    assert!(matches!(err, DomainError::InvalidData(_)), "{err:?}");

    // Original directory contents must be completely restored from `.backup-*`.
    assert_eq!(
        std::fs::read_to_string(target.join("SKILL.md")).unwrap(),
        "original-v1"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("references/keep.md")).unwrap(),
        "precious-data"
    );
    assert!(!target.join("a_partial.md").exists());
    assert!(!target.join("nested").exists());

    // Backup directory must have been cleaned up after rollback.
    let siblings: Vec<String> = std::fs::read_dir(&installed_parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(siblings, vec!["demo-skill".to_string()]);
}
