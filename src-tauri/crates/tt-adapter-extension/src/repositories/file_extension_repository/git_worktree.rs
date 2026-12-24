//! Standard embedded worktree state and deterministic materialization.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gix::bstr::{BStr, ByteSlice};
use gix::refs::Target;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit};

use tt_domain::errors::DomainError;
use tt_domain::models::extension::GitRemote;

use super::directory_ops::{cleanup_temp_directory, create_temp_directory};
use super::git_remote::{branch_ref, tag_ref};

const ORIGIN: &str = "origin";
const MANIFEST_PATH: &str = "manifest.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ManagedRef {
    Branch {
        local_ref: String,
        remote_ref: String,
        tracking_ref: String,
        display_name: String,
    },
    Tag {
        full_ref: String,
        display_name: String,
    },
}

impl ManagedRef {
    pub(super) fn branch(display_name: &str) -> Result<Self, DomainError> {
        let remote_ref = branch_ref(display_name)?;
        let tracking_ref = format!("refs/remotes/origin/{display_name}");
        gix::refs::FullName::try_from(tracking_ref.clone()).map_err(|error| {
            DomainError::InvalidData(format!("Invalid Git tracking reference: {error}"))
        })?;
        Ok(Self::Branch {
            local_ref: remote_ref.clone(),
            remote_ref,
            tracking_ref,
            display_name: display_name.to_string(),
        })
    }

    pub(super) fn tag(display_name: &str) -> Result<Self, DomainError> {
        Ok(Self::Tag {
            full_ref: tag_ref(display_name)?,
            display_name: display_name.to_string(),
        })
    }

    pub(super) fn remote_ref(&self) -> &str {
        match self {
            Self::Branch { remote_ref, .. } => remote_ref,
            Self::Tag { full_ref, .. } => full_ref,
        }
    }

    pub(super) fn fetch_destination(&self) -> &str {
        match self {
            Self::Branch { tracking_ref, .. } => tracking_ref,
            Self::Tag { full_ref, .. } => full_ref,
        }
    }

    pub(super) fn display_name(&self) -> &str {
        match self {
            Self::Branch { display_name, .. } | Self::Tag { display_name, .. } => display_name,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ManagedState {
    pub(super) selected: ManagedRef,
    pub(super) deployed: gix::ObjectId,
    pub(super) remote_url: String,
}

pub(super) struct PreparedCandidate {
    pub(super) manifest: ExtensionManifestMetadata,
    gitlinks: Vec<PathBuf>,
    index: gix::index::File,
}

pub(super) struct ExtensionManifestMetadata {
    pub(super) display_name: String,
    pub(super) version: String,
    pub(super) author: String,
}

pub(super) fn has_standard_embedded_git(extension_path: &Path) -> Result<bool, DomainError> {
    let dot_git = extension_path.join(".git");
    match fs::symlink_metadata(&dot_git) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(true),
        Ok(_) => Err(DomainError::InvalidData(format!(
            "Unsupported embedded Git layout at '{}'",
            dot_git.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to inspect embedded Git layout '{}': {error}",
            dot_git.display()
        ))),
    }
}

pub(super) fn init_embedded(path: &Path) -> Result<gix::Repository, DomainError> {
    let repo = gix::ThreadSafeRepository::init_opts(
        path,
        gix::create::Kind::WithWorktree,
        gix::create::Options {
            destination_must_be_empty: Some(true),
            ..Default::default()
        },
        gix::open::Options::isolated().strict_config(true),
    )
    .map_err(|error| git_error("Failed to initialize embedded Git repository", error))?;
    Ok(repo.to_thread_local())
}

pub(super) fn read_managed_state(repo: &gix::Repository) -> Result<ManagedState, DomainError> {
    let head = repo
        .head()
        .map_err(|error| git_error("Failed to read embedded Git HEAD", error))?;
    let deployed = head
        .id()
        .ok_or_else(|| DomainError::InvalidData("Embedded Git HEAD is unborn".to_string()))?;
    repo.find_commit(deployed.detach())
        .map_err(|error| git_error("Embedded Git HEAD does not point to a commit", error))?;

    if let Some(branch) = head.try_into_referent() {
        let local_ref = utf8_ref(branch.name().as_bstr())?;
        if !local_ref.starts_with("refs/heads/") {
            return Err(DomainError::InvalidData(
                "Embedded Git HEAD does not point to a local branch".to_string(),
            ));
        }
        let remote_name = branch
            .remote_name(gix::remote::Direction::Fetch)
            .ok_or_else(|| {
                DomainError::InvalidData("Embedded Git branch has no fetch remote".to_string())
            })?;
        if !matches!(
            &remote_name,
            gix::remote::Name::Symbol(name) if name.as_ref() == ORIGIN
        ) {
            return Err(DomainError::InvalidData(
                "Embedded Git branch must track the origin remote".to_string(),
            ));
        }
        let remote_ref = branch
            .remote_ref_name(gix::remote::Direction::Fetch)
            .ok_or_else(|| {
                DomainError::InvalidData(
                    "Embedded Git branch has no upstream merge ref".to_string(),
                )
            })?
            .map_err(|error| git_error("Invalid embedded Git upstream ref", error))?;
        let remote_ref = utf8_ref(remote_ref.as_bstr())?;
        let remote = repo
            .find_remote(ORIGIN)
            .map_err(|error| git_error("Failed to open embedded Git remote", error))?;
        let remote_url = remote_url(&remote)?;
        let display_name = remote_ref
            .strip_prefix("refs/heads/")
            .ok_or_else(|| {
                DomainError::InvalidData(
                    "Embedded Git upstream is not a branch reference".to_string(),
                )
            })?
            .to_string();
        let selected = ManagedRef::branch(&display_name)?;
        if !matches!(
            &selected,
            ManagedRef::Branch { local_ref: canonical, .. } if canonical == &local_ref
        ) {
            return Err(DomainError::InvalidData(
                "Embedded Git local branch must match its origin branch".to_string(),
            ));
        }

        return Ok(ManagedState {
            selected,
            deployed: deployed.detach(),
            remote_url,
        });
    }

    let remote = repo
        .find_remote(ORIGIN)
        .map_err(|error| git_error("Failed to open embedded Git origin", error))?;
    let mut tag_refs = remote
        .refspecs(gix::remote::Direction::Fetch)
        .iter()
        .filter_map(|spec| {
            let spec = spec.to_ref();
            let source = spec.source()?;
            let destination = spec.destination()?;
            (source == destination && source.starts_with(b"refs/tags/")).then(|| source.to_owned())
        });
    let full_ref = tag_refs.next().ok_or_else(|| {
        DomainError::InvalidData(
            "Detached embedded Git HEAD has no exact tag fetch refspec".to_string(),
        )
    })?;
    if tag_refs.next().is_some() {
        return Err(DomainError::InvalidData(
            "Detached embedded Git HEAD has ambiguous tag fetch refspecs".to_string(),
        ));
    }
    let full_ref = utf8_ref(full_ref.as_bstr())?;
    let display_name = full_ref
        .strip_prefix("refs/tags/")
        .expect("filtered tag ref")
        .to_string();

    Ok(ManagedState {
        selected: ManagedRef::Tag {
            full_ref,
            display_name,
        },
        deployed: deployed.detach(),
        remote_url: remote_url(&remote)?,
    })
}

pub(super) fn prepare_candidate(
    repo: &gix::Repository,
    commit: gix::ObjectId,
) -> Result<PreparedCandidate, DomainError> {
    let commit = repo
        .find_commit(commit)
        .map_err(|error| git_error("Candidate is not a Git commit", error))?;
    let tree = commit
        .tree()
        .map_err(|error| git_error("Candidate Git commit has no complete tree", error))?;
    let entries = tree
        .traverse()
        .breadthfirst
        .files()
        .map_err(|error| git_error("Failed to traverse candidate Git tree", error))?;

    let mut paths = HashMap::with_capacity(entries.len());
    let mut manifest = None;
    let mut gitlinks = Vec::new();

    for entry in &entries {
        let path = entry.filepath.to_str().map_err(|_| {
            DomainError::InvalidData("Extension Git tree contains a non-UTF-8 path".to_string())
        })?;
        validate_portable_path(path, entry.mode.is_link())?;

        let canonical = gix::utils::str::precompose(Cow::Borrowed(path)).to_lowercase();
        if paths.insert(canonical, entry.mode).is_some() {
            return Err(DomainError::InvalidData(format!(
                "Extension Git tree contains a portable path collision: {path}"
            )));
        }

        if path == MANIFEST_PATH && !entry.mode.is_blob() {
            return Err(DomainError::InvalidData(
                "Extension manifest.json must be a regular file".to_string(),
            ));
        }
        if entry.mode.is_commit() {
            gitlinks.push(PathBuf::from(path));
            continue;
        }

        let expected_kind = if entry.mode.is_tree() {
            gix::object::Kind::Tree
        } else {
            gix::object::Kind::Blob
        };

        if path == MANIFEST_PATH {
            let object = repo
                .find_object(entry.oid)
                .map_err(|error| git_error("Candidate Git manifest object is missing", error))?;
            if object.kind != expected_kind {
                return Err(DomainError::InvalidData(
                    "Extension manifest.json has the wrong object kind".to_string(),
                ));
            }
            let value: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(&object.data).map_err(|error| {
                    DomainError::InvalidData(format!("Invalid extension manifest.json: {error}"))
                })?;
            let string = |field| {
                value
                    .get(field)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            manifest = Some(ExtensionManifestMetadata {
                display_name: string("display_name"),
                version: string("version"),
                author: string("author"),
            });
        } else {
            let header = repo.find_header(entry.oid).map_err(|error| {
                git_error(
                    &format!("Candidate Git object is missing for '{path}'"),
                    error,
                )
            })?;
            if header.kind() != expected_kind {
                return Err(DomainError::InvalidData(format!(
                    "Extension Git tree entry '{path}' has the wrong object kind"
                )));
            }
        }
    }

    validate_tree_prefixes(&paths)?;
    let manifest = manifest.ok_or_else(|| {
        DomainError::InvalidData("Extension manifest.json is missing".to_string())
    })?;
    let index = repo
        .index_from_tree(&tree.id)
        .map_err(|error| git_error("Failed to build candidate Git index", error))?;

    Ok(PreparedCandidate {
        manifest,
        gitlinks,
        index,
    })
}

pub(super) fn materialize_candidate(
    repo: &gix::Repository,
    workdir: &Path,
    prepared: &mut PreparedCandidate,
) -> Result<(), DomainError> {
    clear_payload(workdir)?;
    checkout_prepared_into_empty_workdir(repo, workdir, prepared)
}

pub(super) fn apply_worktree_transaction(
    repo: &gix::Repository,
    workdir: &Path,
    prepared: Option<&mut PreparedCandidate>,
    commit_git_state: impl FnOnce() -> Result<(), DomainError>,
) -> Result<(), DomainError> {
    let config_path = repo.git_dir().join("config");
    let index_path = repo.git_dir().join("index");
    let original_config = read_optional_file(&config_path)?;
    let original_index = read_optional_file(&index_path)?;

    let backup = if prepared.is_some() {
        Some(move_payload_to_backup(workdir)?)
    } else {
        None
    };

    let outcome = (|| -> Result<(), DomainError> {
        if let Some(prepared) = prepared {
            checkout_prepared_into_empty_workdir(repo, workdir, prepared)?;
        }
        commit_git_state()
    })();

    match outcome {
        Ok(()) => {
            if let Some(backup_dir) = backup {
                cleanup_temp_directory(&backup_dir);
            }
            Ok(())
        }
        Err(error) => {
            restore_optional_file(&config_path, original_config.as_deref());
            restore_optional_file(&index_path, original_index.as_deref());
            if let Some(backup_dir) = backup {
                let clear_ok = match clear_payload(workdir) {
                    Ok(()) => true,
                    Err(clear_err) => {
                        tracing::warn!(
                            "Failed to clear partial extension worktree '{}' during rollback: {clear_err}",
                            workdir.display()
                        );
                        false
                    }
                };
                let restore_ok = restore_payload_from_backup(&backup_dir, workdir);
                if clear_ok && restore_ok {
                    cleanup_temp_directory(&backup_dir);
                } else {
                    tracing::warn!(
                        "Preserving extension backup directory '{}' because rollback did not complete cleanly (clear_ok={clear_ok}, restore_ok={restore_ok})",
                        backup_dir.display()
                    );
                }
            }
            Err(error)
        }
    }
}

fn checkout_prepared_into_empty_workdir(
    repo: &gix::Repository,
    workdir: &Path,
    prepared: &mut PreparedCandidate,
) -> Result<(), DomainError> {
    let mut options = repo
        .checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)
        .map_err(|error| git_error("Failed to configure Git checkout", error))?;
    options.destination_is_initially_empty = true;
    options.overwrite_existing = false;
    options.keep_going = false;
    options.fs.symlink = false;
    options.filters.options_mut().drivers.clear();
    options.filter_process_delay = gix::filter::plumbing::driver::apply::Delay::Forbid;

    let interrupted = AtomicBool::new(false);
    let outcome = gix::worktree::state::checkout(
        &mut prepared.index,
        workdir,
        repo.objects
            .clone()
            .into_arc()
            .map_err(|error| git_error("Failed to prepare Git object database", error))?,
        &gix::progress::Discard,
        &gix::progress::Discard,
        &interrupted,
        options,
    )
    .map_err(|error| git_error("Failed to materialize extension Git worktree", error))?;

    if interrupted.load(std::sync::atomic::Ordering::Relaxed)
        || !outcome.collisions.is_empty()
        || !outcome.errors.is_empty()
        || !outcome.delayed_paths_unknown.is_empty()
        || !outcome.delayed_paths_unprocessed.is_empty()
    {
        return Err(DomainError::InternalError(
            "Extension Git checkout did not complete cleanly".to_string(),
        ));
    }

    for path in &prepared.gitlinks {
        fs::create_dir_all(workdir.join(path)).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to materialize Git submodule placeholder '{}': {error}",
                path.display()
            ))
        })?;
    }
    prepared
        .index
        .write(Default::default())
        .map_err(|error| git_error("Failed to write extension Git index", error))?;
    Ok(())
}

fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>, DomainError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to read embedded Git state file '{}': {error}",
            path.display()
        ))),
    }
}

fn restore_optional_file(path: &Path, bytes: Option<&[u8]>) {
    let result = match bytes {
        Some(content) => fs::write(path, content),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    };
    if let Err(error) = result {
        tracing::warn!(
            "Failed to restore embedded Git state file '{}' during rollback: {error}",
            path.display()
        );
    }
}

fn move_payload_to_backup(workdir: &Path) -> Result<PathBuf, DomainError> {
    let parent = workdir.parent().ok_or_else(|| {
        DomainError::InternalError(format!(
            "Failed to resolve parent directory for '{}'",
            workdir.display()
        ))
    })?;
    let backup_dir = create_temp_directory(parent, "tmp-extension-backup")?;
    let mut moved = Vec::new();
    let entries = fs::read_dir(workdir).map_err(|error| {
        cleanup_temp_directory(&backup_dir);
        DomainError::InternalError(format!(
            "Failed to read extension directory '{}': {error}",
            workdir.display()
        ))
    })?;

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                if rollback_moved_entries(&backup_dir, workdir, &moved) {
                    cleanup_temp_directory(&backup_dir);
                } else {
                    tracing::warn!(
                        "Preserving extension backup directory '{}' after partial backup rollback failure",
                        backup_dir.display()
                    );
                }
                return Err(DomainError::InternalError(format!(
                    "Failed to read extension directory entry '{}': {error}",
                    workdir.display()
                )));
            }
        };
        let file_name = entry.file_name();
        if file_name == ".git" {
            continue;
        }
        let source = entry.path();
        let destination = backup_dir.join(&file_name);
        if let Err(error) = fs::rename(&source, &destination) {
            if rollback_moved_entries(&backup_dir, workdir, &moved) {
                cleanup_temp_directory(&backup_dir);
            } else {
                tracing::warn!(
                    "Preserving extension backup directory '{}' after partial backup rollback failure",
                    backup_dir.display()
                );
            }
            return Err(DomainError::InternalError(format!(
                "Failed to back up extension payload '{}': {error}",
                source.display()
            )));
        }
        moved.push(file_name);
    }

    Ok(backup_dir)
}

fn rollback_moved_entries(backup_dir: &Path, workdir: &Path, moved: &[std::ffi::OsString]) -> bool {
    let mut all_restored = true;
    for file_name in moved {
        let source = backup_dir.join(file_name);
        let destination = workdir.join(file_name);
        if let Err(error) = fs::rename(&source, &destination) {
            all_restored = false;
            tracing::warn!(
                "Failed to restore backed-up extension entry '{}' during backup rollback: {error}",
                destination.display()
            );
        }
    }
    all_restored
}

fn restore_payload_from_backup(backup_dir: &Path, workdir: &Path) -> bool {
    let entries = match fs::read_dir(backup_dir) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(
                "Failed to read extension backup directory '{}' during rollback: {error}",
                backup_dir.display()
            );
            return false;
        }
    };
    let mut all_restored = true;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(
                    "Failed to read extension backup entry in '{}' during rollback: {error}",
                    backup_dir.display()
                );
                all_restored = false;
                continue;
            }
        };
        let file_name = entry.file_name();
        let source = entry.path();
        let destination = workdir.join(&file_name);
        if let Err(error) = fs::rename(&source, &destination) {
            tracing::warn!(
                "Failed to restore extension payload '{}' during rollback: {error}",
                destination.display()
            );
            all_restored = false;
        }
    }
    all_restored
}

pub(super) fn configure_install(
    repo: &gix::Repository,
    remote_url: &str,
    selected: &ManagedRef,
) -> Result<(), DomainError> {
    update_config(repo, |config| {
        set_config(config, "core", None, "symlinks", "false")?;
        set_config(config, "remote", Some(ORIGIN), "url", remote_url)?;
        let refspec = format!(
            "+{}:{}",
            selected.remote_ref(),
            selected.fetch_destination()
        );
        set_config(config, "remote", Some(ORIGIN), "fetch", &refspec)?;

        if let ManagedRef::Branch {
            local_ref,
            remote_ref,
            ..
        } = selected
        {
            let local_name = local_ref
                .strip_prefix("refs/heads/")
                .expect("branch local ref");
            set_config(config, "branch", Some(local_name), "remote", ORIGIN)?;
            set_config(config, "branch", Some(local_name), "merge", remote_ref)?;
        }
        Ok(())
    })
}

pub(super) fn configure_symlink_policy(repo: &gix::Repository) -> Result<(), DomainError> {
    update_config(repo, |config| {
        set_config(config, "core", None, "symlinks", "false")
    })
}

pub(super) fn configure_branch_switch(
    repo: &gix::Repository,
    selected: &ManagedRef,
) -> Result<(), DomainError> {
    let ManagedRef::Branch {
        local_ref,
        remote_ref,
        ..
    } = selected
    else {
        return Err(DomainError::InvalidData(
            "Extension switch target is not a branch".to_string(),
        ));
    };
    let local_name = local_ref
        .strip_prefix("refs/heads/")
        .expect("branch local ref");
    let refspec = format!(
        "+{}:{}",
        selected.remote_ref(),
        selected.fetch_destination()
    );

    update_config(repo, |config| {
        set_config(config, "core", None, "symlinks", "false")?;
        {
            let mut origin = config
                .section_mut("remote", Some(ORIGIN.as_bytes().as_bstr()))
                .map_err(|error| git_error("Embedded Git origin is missing", error))?;
            while origin.remove("fetch").is_some() {}
        }
        set_config(config, "remote", Some(ORIGIN), "fetch", &refspec)?;
        set_config(config, "branch", Some(local_name), "remote", ORIGIN)?;
        set_config(config, "branch", Some(local_name), "merge", remote_ref)
    })
}

pub(super) fn create_tracking_ref(
    repo: &gix::Repository,
    name: &str,
    commit: gix::ObjectId,
) -> Result<(), DomainError> {
    apply_ref_edits(
        repo,
        [ref_edit(
            name,
            Target::Object(commit),
            PreviousValue::Any,
            "record remote branch",
        )?],
    )
}

pub(super) fn finalize_install_ref(
    repo: &gix::Repository,
    selected: &ManagedRef,
    commit: gix::ObjectId,
) -> Result<(), DomainError> {
    match selected {
        ManagedRef::Branch { local_ref, .. } => {
            apply_ref_edits(
                repo,
                [
                    ref_edit(
                        local_ref,
                        Target::Object(commit),
                        PreviousValue::MustNotExist,
                        "install extension",
                    )?,
                    ref_edit(
                        "HEAD",
                        Target::Symbolic(local_ref.as_str().try_into().map_err(|error| {
                            git_error("Invalid embedded Git branch ref", error)
                        })?),
                        PreviousValue::Any,
                        "select extension branch",
                    )?,
                ],
            )
        }
        ManagedRef::Tag { .. } => apply_ref_edits(
            repo,
            [ref_edit(
                "HEAD",
                Target::Object(commit),
                PreviousValue::Any,
                "install extension tag",
            )?],
        ),
    }
}

pub(super) fn finalize_branch_switch(
    repo: &gix::Repository,
    selected: &ManagedRef,
    commit: gix::ObjectId,
) -> Result<(), DomainError> {
    let ManagedRef::Branch { local_ref, .. } = selected else {
        return Err(DomainError::InvalidData(
            "Extension switch target is not a branch".to_string(),
        ));
    };
    apply_ref_edits(
        repo,
        [
            ref_edit(
                local_ref,
                Target::Object(commit),
                PreviousValue::Any,
                "switch extension branch",
            )?,
            ref_edit(
                "HEAD",
                Target::Symbolic(
                    local_ref
                        .as_str()
                        .try_into()
                        .map_err(|error| git_error("Invalid embedded Git branch ref", error))?,
                ),
                PreviousValue::Any,
                "select extension branch",
            )?,
        ],
    )
}

pub(super) fn advance_deployed_ref(
    repo: &gix::Repository,
    selected: &ManagedRef,
    previous: gix::ObjectId,
    next: gix::ObjectId,
) -> Result<(), DomainError> {
    let name = match selected {
        ManagedRef::Branch { local_ref, .. } => local_ref.as_str(),
        ManagedRef::Tag { .. } => "HEAD",
    };
    apply_ref_edits(
        repo,
        [ref_edit(
            name,
            Target::Object(next),
            PreviousValue::MustExistAndMatch(Target::Object(previous)),
            "update extension",
        )?],
    )
}

pub(super) fn validate_install_folder(name: &str) -> Result<(), DomainError> {
    if name.starts_with('.') {
        return Err(DomainError::InvalidData(format!(
            "Extension folder name must not start with '.': '{name}'"
        )));
    }
    validate_portable_path(name, false)
}

fn validate_portable_path(path: &str, is_symlink: bool) -> Result<(), DomainError> {
    let leaf_index = path.split('/').count().saturating_sub(1);
    for (index, component) in path.split('/').enumerate() {
        let mode = (is_symlink && index == leaf_index)
            .then_some(gix::validate::path::component::Mode::Symlink);
        gix::validate::path::component(component.as_bytes().as_bstr(), mode, Default::default())
            .map_err(|error| {
                DomainError::InvalidData(format!(
                    "Extension Git tree contains invalid path '{path}': {error}"
                ))
            })?;
    }
    Ok(())
}

fn validate_tree_prefixes(
    paths: &HashMap<String, gix::objs::tree::EntryMode>,
) -> Result<(), DomainError> {
    for path in paths.keys() {
        for (index, _) in path.match_indices('/') {
            let prefix = &path[..index];
            match paths.get(prefix) {
                Some(mode) if mode.is_tree() => {}
                _ => {
                    return Err(DomainError::InvalidData(format!(
                        "Extension Git tree has an invalid file/directory shape at '{prefix}'"
                    )));
                }
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_directory_link(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let attrs = metadata.file_attributes();
    (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 && (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
}

#[cfg(not(windows))]
fn is_directory_link(_metadata: &fs::Metadata) -> bool {
    false
}

fn remove_payload_entry(path: &Path) -> Result<(), DomainError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| git_error("Failed to inspect extension payload", error))?;
    let file_type = metadata.file_type();
    if is_directory_link(&metadata) {
        // On Windows, junctions and directory symlinks must be removed via `remove_dir`
        // (never recursing into the target directory).
        return fs::remove_dir(path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to remove extension directory link '{}': {error}",
                path.display()
            ))
        });
    }
    if file_type.is_symlink() || !file_type.is_dir() {
        return fs::remove_file(path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to clear extension payload '{}': {error}",
                path.display()
            ))
        });
    }

    for child in fs::read_dir(path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read extension payload directory '{}': {error}",
            path.display()
        ))
    })? {
        let child = child.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read extension payload entry '{}': {error}",
                path.display()
            ))
        })?;
        remove_payload_entry(&child.path())?;
    }

    fs::remove_dir(path).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to remove extension payload directory '{}': {error}",
            path.display()
        ))
    })
}

fn clear_payload(workdir: &Path) -> Result<(), DomainError> {
    for entry in fs::read_dir(workdir).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read extension directory '{}': {error}",
            workdir.display()
        ))
    })? {
        let entry = entry.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read extension directory entry '{}': {error}",
                workdir.display()
            ))
        })?;
        if entry.file_name() == ".git" {
            continue;
        }
        remove_payload_entry(&entry.path())?;
    }
    Ok(())
}

fn remote_url(remote: &gix::Remote<'_>) -> Result<String, DomainError> {
    let url = remote
        .url(gix::remote::Direction::Fetch)
        .ok_or_else(|| {
            DomainError::InvalidData("Embedded Git remote has no fetch URL".to_string())
        })?
        .to_bstring();
    let url = url.to_str().map_err(|_| {
        DomainError::InvalidData("Embedded Git remote URL is not UTF-8".to_string())
    })?;
    Ok(GitRemote::parse(url)?.url().to_string())
}

fn utf8_ref(name: &BStr) -> Result<String, DomainError> {
    name.to_str()
        .map(str::to_owned)
        .map_err(|_| DomainError::InvalidData("Embedded Git ref name is not UTF-8".to_string()))
}

fn update_config(
    repo: &gix::Repository,
    update: impl FnOnce(&mut gix::config::File) -> Result<(), DomainError>,
) -> Result<(), DomainError> {
    let path = repo.git_dir().join("config");
    let mut config =
        gix::config::File::from_path_no_includes(path.clone(), gix::config::Source::Local)
            .map_err(|error| git_error("Failed to read embedded Git config", error))?;
    update(&mut config)?;

    let mut lock = gix::lock::File::acquire_to_update_resource(
        &path,
        gix::lock::acquire::Fail::Immediately,
        None,
    )
    .map_err(|error| git_error("Failed to lock embedded Git config", error))?;
    config
        .write_to(&mut lock)
        .map_err(|error| git_error("Failed to write embedded Git config", error))?;
    lock.commit()
        .map_err(|error| git_error("Failed to commit embedded Git config", error))?;
    Ok(())
}

fn set_config(
    config: &mut gix::config::File,
    section: &str,
    subsection: Option<&str>,
    key: &str,
    value: &str,
) -> Result<(), DomainError> {
    config
        .set_raw_value_by(
            section,
            subsection.map(|value| value.as_bytes().as_bstr()),
            key,
            value.as_bytes().as_bstr(),
        )
        .map_err(|error| git_error("Failed to update embedded Git config", error))?;
    Ok(())
}

fn ref_edit(
    name: &str,
    new: Target,
    expected: PreviousValue,
    message: &str,
) -> Result<RefEdit, DomainError> {
    Ok(RefEdit {
        name: name
            .try_into()
            .map_err(|error| git_error("Invalid embedded Git ref", error))?,
        deref: false,
        change: Change::Update {
            log: LogChange {
                message: message.into(),
                ..Default::default()
            },
            expected,
            new,
        },
    })
}

fn apply_ref_edits(
    repo: &gix::Repository,
    edits: impl IntoIterator<Item = RefEdit>,
) -> Result<(), DomainError> {
    let signature = gix::actor::Signature {
        name: "TauriTavern".into(),
        email: "noreply@tauritavern.local".into(),
        time: gix::date::Time::now_utc(),
    };
    let mut time = gix::date::parse::TimeBuf::default();
    repo.edit_references_as(edits, Some(signature.to_ref(&mut time)))
        .map_err(|error| git_error("Failed to update embedded Git refs", error))?;
    Ok(())
}

fn git_error(context: &str, error: impl std::fmt::Display) -> DomainError {
    DomainError::InternalError(format!("{context}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_commit(
        repo: &gix::Repository,
        mut entries: Vec<gix::objs::tree::Entry>,
    ) -> gix::ObjectId {
        entries.sort();
        let tree = repo
            .write_object(&gix::objs::Tree { entries })
            .expect("write tree")
            .detach();
        let signature = gix::actor::Signature {
            name: "TauriTavern Test".into(),
            email: "test@tauritavern.local".into(),
            time: gix::date::Time::now_utc(),
        };
        repo.write_object(&gix::objs::Commit {
            tree,
            parents: Default::default(),
            author: signature.clone(),
            committer: signature,
            encoding: None,
            message: "fixture".into(),
            extra_headers: Vec::new(),
        })
        .expect("write commit")
        .detach()
    }

    fn blob_entry(
        repo: &gix::Repository,
        name: &str,
        data: &[u8],
        kind: gix::objs::tree::EntryKind,
    ) -> gix::objs::tree::Entry {
        gix::objs::tree::Entry {
            mode: kind.into(),
            filename: name.into(),
            oid: repo.write_blob(data).expect("write blob").detach(),
        }
    }

    #[test]
    fn portable_path_rejects_reserved_and_git_names() {
        assert!(validate_portable_path("src/main.js", false).is_ok());
        assert!(validate_portable_path(".git/config", false).is_err());
        assert!(validate_portable_path("CON/file.js", false).is_err());
        assert!(validate_portable_path("bad./file.js", false).is_err());
        assert!(validate_portable_path(".gitmodules", true).is_err());
    }

    #[test]
    fn tree_prefixes_require_directories() {
        let mut paths = HashMap::new();
        paths.insert("src".to_string(), gix::objs::tree::EntryKind::Tree.into());
        paths.insert(
            "src/main.js".to_string(),
            gix::objs::tree::EntryKind::Blob.into(),
        );
        assert!(validate_tree_prefixes(&paths).is_ok());

        paths.insert("src".to_string(), gix::objs::tree::EntryKind::Blob.into());
        assert!(validate_tree_prefixes(&paths).is_err());
    }

    #[test]
    fn preflight_rejects_missing_and_wrong_kind_payload_objects() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = init_embedded(temp.path()).expect("init repository");
        let manifest = br#"{
            "display_name":"Fixture",
            "version":"1.0.0",
            "author":"TauriTavern"
        }"#;

        let missing = gix::ObjectId::from_hex(b"1111111111111111111111111111111111111111")
            .expect("missing object id");
        let missing_commit = write_commit(
            &repo,
            vec![
                blob_entry(
                    &repo,
                    MANIFEST_PATH,
                    manifest,
                    gix::objs::tree::EntryKind::Blob,
                ),
                gix::objs::tree::Entry {
                    mode: gix::objs::tree::EntryKind::Blob.into(),
                    filename: "payload.txt".into(),
                    oid: missing,
                },
            ],
        );
        assert!(prepare_candidate(&repo, missing_commit).is_err());

        let tree = repo
            .write_object(&gix::objs::Tree {
                entries: Vec::new(),
            })
            .expect("write wrong-kind tree")
            .detach();
        let wrong_kind_commit = write_commit(
            &repo,
            vec![
                blob_entry(
                    &repo,
                    MANIFEST_PATH,
                    manifest,
                    gix::objs::tree::EntryKind::Blob,
                ),
                gix::objs::tree::Entry {
                    mode: gix::objs::tree::EntryKind::Blob.into(),
                    filename: "payload.txt".into(),
                    oid: tree,
                },
            ],
        );
        assert!(prepare_candidate(&repo, wrong_kind_commit).is_err());
    }

    #[test]
    fn materializes_candidate_and_round_trips_standard_branch_state() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = init_embedded(temp.path()).expect("init repository");
        fs::write(temp.path().join("stale.txt"), "stale").expect("write stale payload");

        let manifest = br#"{
            "display_name":"Fixture",
            "version":"1.2.3",
            "author":{"name":"TauriTavern"}
        }"#;
        let missing_gitlink =
            gix::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
        let commit = write_commit(
            &repo,
            vec![
                blob_entry(
                    &repo,
                    "manifest.json",
                    manifest,
                    gix::objs::tree::EntryKind::Blob,
                ),
                blob_entry(
                    &repo,
                    "target.txt",
                    b"target",
                    gix::objs::tree::EntryKind::Blob,
                ),
                blob_entry(
                    &repo,
                    "shortcut",
                    b"target.txt",
                    gix::objs::tree::EntryKind::Link,
                ),
                gix::objs::tree::Entry {
                    mode: gix::objs::tree::EntryKind::Commit.into(),
                    filename: "submodule".into(),
                    oid: missing_gitlink,
                },
            ],
        );
        let selected = ManagedRef::Branch {
            local_ref: "refs/heads/feature/mobile".to_string(),
            remote_ref: "refs/heads/feature/mobile".to_string(),
            tracking_ref: "refs/remotes/origin/feature/mobile".to_string(),
            display_name: "feature/mobile".to_string(),
        };

        create_tracking_ref(&repo, selected.fetch_destination(), commit).unwrap();
        let mut prepared = prepare_candidate(&repo, commit).expect("preflight candidate");
        assert_eq!(prepared.manifest.display_name, "Fixture");
        assert_eq!(prepared.manifest.author, "");
        materialize_candidate(&repo, temp.path(), &mut prepared).expect("materialize candidate");
        configure_install(
            &repo,
            "https://git.example.test/group/fixture.git",
            &selected,
        )
        .expect("configure repository");
        finalize_install_ref(&repo, &selected, commit).expect("finalize repository state");

        assert!(!temp.path().join("stale.txt").exists());
        assert_eq!(
            fs::read(temp.path().join("shortcut")).unwrap(),
            b"target.txt"
        );
        assert!(
            fs::symlink_metadata(temp.path().join("shortcut"))
                .unwrap()
                .file_type()
                .is_file()
        );
        assert!(temp.path().join("submodule").is_dir());
        drop(prepared);
        drop(repo);

        let reopened = super::super::git_remote::open_embedded(temp.path()).unwrap();
        let state = read_managed_state(&reopened).expect("read managed state");
        assert_eq!(state.deployed, commit);
        assert_eq!(state.selected, selected);
        assert_eq!(
            state.remote_url,
            "https://git.example.test/group/fixture.git"
        );
        assert!(
            fs::read_to_string(temp.path().join(".git/config"))
                .unwrap()
                .contains("symlinks = false")
        );
    }

    #[test]
    fn preflight_rejects_portable_collisions_before_payload_changes() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = init_embedded(temp.path()).expect("init repository");
        fs::write(temp.path().join("keep.txt"), "keep").expect("write payload sentinel");
        let commit = write_commit(
            &repo,
            vec![
                blob_entry(
                    &repo,
                    "manifest.json",
                    br#"{"display_name":"Fixture","version":"1","author":"Test"}"#,
                    gix::objs::tree::EntryKind::Blob,
                ),
                blob_entry(&repo, "Readme.md", b"one", gix::objs::tree::EntryKind::Blob),
                blob_entry(&repo, "README.md", b"two", gix::objs::tree::EntryKind::Blob),
            ],
        );

        assert!(prepare_candidate(&repo, commit).is_err());
        assert_eq!(
            fs::read_to_string(temp.path().join("keep.txt")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn validate_install_folder_rejects_dot_prefixed_names() {
        assert!(validate_install_folder("valid-ext").is_ok());
        assert!(validate_install_folder(".hidden").is_err());
        assert!(validate_install_folder(".git").is_err());
        assert!(validate_install_folder(".tmp-extension-install-1").is_err());
    }

    #[test]
    fn transactional_worktree_rolls_back_payload_and_git_state_on_commit_failure() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let workdir = temp.path().join("demo");
        fs::create_dir_all(&workdir).expect("create workdir");
        let repo = init_embedded(&workdir).expect("init repository");

        let v1_manifest = br#"{"display_name":"Demo","version":"1.0.0","author":"Test"}"#;
        let v2_manifest = br#"{"display_name":"Demo","version":"2.0.0","author":"Test"}"#;
        let v1 = write_commit(
            &repo,
            vec![
                blob_entry(
                    &repo,
                    "manifest.json",
                    v1_manifest,
                    gix::objs::tree::EntryKind::Blob,
                ),
                blob_entry(&repo, "old.txt", b"v1", gix::objs::tree::EntryKind::Blob),
            ],
        );
        let v2 = write_commit(
            &repo,
            vec![
                blob_entry(
                    &repo,
                    "manifest.json",
                    v2_manifest,
                    gix::objs::tree::EntryKind::Blob,
                ),
                blob_entry(&repo, "new.txt", b"v2", gix::objs::tree::EntryKind::Blob),
            ],
        );
        let selected = ManagedRef::branch("main").expect("branch ref");
        let mut prepared_v1 = prepare_candidate(&repo, v1).expect("prepare v1");
        materialize_candidate(&repo, &workdir, &mut prepared_v1).expect("materialize v1");
        configure_install(&repo, "https://git.example.test/group/demo.git", &selected)
            .expect("configure v1");
        finalize_install_ref(&repo, &selected, v1).expect("finalize v1");

        let config_before = fs::read_to_string(workdir.join(".git/config")).unwrap();
        let mut prepared_v2 = prepare_candidate(&repo, v2).expect("prepare v2");

        let err = apply_worktree_transaction(&repo, &workdir, Some(&mut prepared_v2), || {
            configure_branch_switch(&repo, &ManagedRef::branch("dev")?)?;
            Err(DomainError::InternalError("simulated ref failure".into()))
        })
        .expect_err("simulated commit failure must return error");
        assert!(err.to_string().contains("simulated ref failure"));

        assert_eq!(fs::read_to_string(workdir.join("old.txt")).unwrap(), "v1");
        assert!(!workdir.join("new.txt").exists());
        assert_eq!(
            fs::read_to_string(workdir.join(".git/config")).unwrap(),
            config_before
        );
        drop(prepared_v2);
        drop(repo);
        let reopened = super::super::git_remote::open_embedded(&workdir).expect("reopen repo");
        let state = read_managed_state(&reopened).expect("state after rollback");
        assert_eq!(state.deployed, v1);
    }

    #[cfg(windows)]
    #[test]
    fn clear_payload_removes_windows_junction_without_deleting_target_contents() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let workdir = temp.path().join("ext");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&workdir).expect("create workdir");
        fs::create_dir_all(&outside).expect("create outside");
        fs::write(outside.join("important.txt"), b"keep-me").expect("write target file");

        let junction = workdir.join("linked-dir");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .status()
            .expect("spawn mklink /J");
        assert!(status.success(), "mklink /J must succeed");

        clear_payload(&workdir).expect("clear payload");

        assert!(!junction.exists());
        assert_eq!(
            fs::read_to_string(outside.join("important.txt")).unwrap(),
            "keep-me"
        );
    }

    #[test]
    fn restore_payload_from_backup_returns_false_and_preserves_backup_on_rename_conflict() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let backup_dir = temp.path().join("backup");
        let workdir = temp.path().join("workdir");
        fs::create_dir_all(&backup_dir).expect("create backup dir");
        fs::create_dir_all(workdir.join("conflict")).expect("create conflicting directory");
        fs::write(workdir.join("conflict/blocker.txt"), b"blocker").expect("write blocker");
        fs::write(backup_dir.join("conflict"), b"original-payload").expect("write backed up file");
        fs::write(backup_dir.join("ok.txt"), b"restored").expect("write restorable file");

        let restored_all = restore_payload_from_backup(&backup_dir, &workdir);

        assert!(!restored_all, "rename conflict must report partial failure");
        assert_eq!(
            fs::read_to_string(workdir.join("ok.txt")).unwrap(),
            "restored"
        );
        assert_eq!(
            fs::read_to_string(backup_dir.join("conflict")).unwrap(),
            "original-payload",
            "unrestored entry must remain intact in backup_dir"
        );
    }

    #[test]
    fn rollback_moved_entries_restores_entries_and_reports_conflicts() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let backup_dir = temp.path().join("backup");
        let workdir = temp.path().join("workdir");
        fs::create_dir_all(backup_dir.join("sub")).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        fs::write(backup_dir.join("a.txt"), b"alpha").unwrap();
        fs::write(backup_dir.join("sub/b.txt"), b"beta").unwrap();

        let moved = vec![
            std::ffi::OsString::from("a.txt"),
            std::ffi::OsString::from("sub"),
        ];
        assert!(rollback_moved_entries(&backup_dir, &workdir, &moved));
        assert_eq!(fs::read(workdir.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(workdir.join("sub/b.txt")).unwrap(), b"beta");
        assert!(!backup_dir.join("a.txt").exists());
        assert!(!backup_dir.join("sub").exists());

        // Partial rollback conflict returns false and preserves the conflicting entry in backup.
        fs::write(backup_dir.join("ok.txt"), b"ok").unwrap();
        fs::write(backup_dir.join("collide"), b"original").unwrap();
        fs::create_dir_all(workdir.join("collide")).unwrap();
        fs::write(workdir.join("collide/blocker.txt"), b"blocker").unwrap();

        let moved_conflict = vec![
            std::ffi::OsString::from("ok.txt"),
            std::ffi::OsString::from("collide"),
        ];
        assert!(!rollback_moved_entries(
            &backup_dir,
            &workdir,
            &moved_conflict
        ));
        assert_eq!(fs::read(workdir.join("ok.txt")).unwrap(), b"ok");
        assert_eq!(fs::read(backup_dir.join("collide")).unwrap(), b"original");
    }

    #[test]
    fn move_payload_to_backup_rolls_back_moved_entries_when_midway_rename_fails() {
        let temp = tempfile::tempdir().expect("create temp dir");

        #[cfg(unix)]
        {
            struct UnlinkSymlinkGuard(PathBuf);
            impl Drop for UnlinkSymlinkGuard {
                fn drop(&mut self) {
                    let _ = fs::remove_file(&self.0);
                }
            }

            // Point `parent/.git` at `parent` itself (`.`) and pass `parent/.git` as `workdir`.
            // `move_payload_to_backup` creates `.tmp-extension-backup-<uuid>` inside `parent`
            // before calling `read_dir(workdir)`, skips `.git`, moves earlier payload entries,
            // and then attempts `fs::rename(backup_dir, backup_dir/.tmp-extension-backup-<uuid>)`.
            // Moving a directory into itself deterministically fails with `EINVAL` in the VFS
            // layer across APFS/ext4/tmpfs/btrfs/overlayfs and even as root (no `chmod` needed).
            let parent = temp.path().join("sandbox");
            fs::create_dir_all(parent.join("dir_one")).unwrap();
            fs::write(parent.join("alpha.txt"), b"alpha").unwrap();
            fs::write(parent.join("dir_one/one.txt"), b"one").unwrap();

            // Prefix with `.aaa_` so entries sort before `.tmp-extension-backup-*` on sorted
            // filesystems (APFS) and precede the newly-created backup dir on insertion-ordered
            // filesystems (tmpfs); 32 entries across 3 attempts also cover hash-ordered dirs.
            let prefixed_names: Vec<String> = (0..32).map(|i| format!(".aaa_{i:02}.txt")).collect();
            for name in &prefixed_names {
                fs::write(parent.join(name), name.as_bytes()).unwrap();
            }

            let workdir = parent.join(".git");
            std::os::unix::fs::symlink(".", &workdir).expect("create self-referencing .git link");
            let _unlink_guard = UnlinkSymlinkGuard(workdir.clone());

            for _ in 0..3 {
                let err = move_payload_to_backup(&workdir)
                    .expect_err("renaming backup dir into itself must fail and roll back");
                assert!(matches!(err, DomainError::InternalError(_)));

                assert_eq!(fs::read(parent.join("alpha.txt")).unwrap(), b"alpha");
                assert_eq!(fs::read(parent.join("dir_one/one.txt")).unwrap(), b"one");
                for name in &prefixed_names {
                    assert_eq!(fs::read(parent.join(name)).unwrap(), name.as_bytes());
                }
                assert!(
                    fs::symlink_metadata(&workdir)
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    ".git entry must remain untouched"
                );

                let leftover_backups: Vec<_> = fs::read_dir(&parent)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".tmp-extension-backup-")
                    })
                    .collect();
                assert!(
                    leftover_backups.is_empty(),
                    "clean mid-way backup rollback must remove temp backup dir"
                );
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            let parent = temp.path().join("extensions");
            let workdir = parent.join("demo");
            fs::create_dir_all(workdir.join(".git")).unwrap();
            fs::create_dir_all(workdir.join("dir_one")).unwrap();
            fs::write(workdir.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
            fs::write(workdir.join("alpha.txt"), b"alpha").unwrap();
            fs::write(workdir.join("beta.txt"), b"beta").unwrap();
            fs::write(workdir.join("dir_one/one.txt"), b"one").unwrap();
            fs::write(workdir.join("zzz_locked.txt"), b"locked").unwrap();

            // Lock a regular file that appears after at least one other non-.git entry in OS
            // `read_dir` order using `share_mode(0)` (no `FILE_SHARE_DELETE`), which blocks
            // `fs::rename` with `ERROR_SHARING_VIOLATION` even under Administrator privileges.
            let ordered: Vec<_> = fs::read_dir(&workdir)
                .unwrap()
                .map(|entry| entry.unwrap())
                .filter(|entry| entry.file_name() != ".git")
                .collect();
            let locked_file = ordered
                .iter()
                .enumerate()
                .rev()
                .find(|(idx, entry)| *idx >= 1 && entry.path().is_file())
                .map(|(_, entry)| entry.path())
                .expect("at least one file appears after another payload entry");
            let lock_handle = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&locked_file)
                .expect("open file with share_mode(0)");

            let err = move_payload_to_backup(&workdir)
                .expect_err("mid-way rename failure on locked file must abort and roll back");
            drop(lock_handle);

            assert!(matches!(err, DomainError::InternalError(_)));
            assert_eq!(fs::read(workdir.join("alpha.txt")).unwrap(), b"alpha");
            assert_eq!(fs::read(workdir.join("beta.txt")).unwrap(), b"beta");
            assert_eq!(fs::read(workdir.join("dir_one/one.txt")).unwrap(), b"one");
            assert_eq!(fs::read(workdir.join("zzz_locked.txt")).unwrap(), b"locked");
            assert_eq!(
                fs::read(workdir.join(".git/HEAD")).unwrap(),
                b"ref: refs/heads/main\n"
            );

            let leftover_backups: Vec<_> = fs::read_dir(&parent)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".tmp-extension-backup-")
                })
                .collect();
            assert!(
                leftover_backups.is_empty(),
                "clean mid-way backup rollback must remove temp backup dir"
            );
        }
    }

    #[test]
    fn has_standard_embedded_git_rejects_git_file_and_symlink() {
        let temp = tempfile::tempdir().expect("create temp dir");

        let plain = temp.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert!(!has_standard_embedded_git(&plain).unwrap());

        let standard = temp.path().join("standard");
        fs::create_dir_all(standard.join(".git")).unwrap();
        assert!(has_standard_embedded_git(&standard).unwrap());

        let git_file = temp.path().join("git-file");
        fs::create_dir_all(&git_file).unwrap();
        fs::write(git_file.join(".git"), b"gitdir: ../external.git\n").unwrap();
        let err =
            has_standard_embedded_git(&git_file).expect_err(".git regular file must be rejected");
        assert!(matches!(err, DomainError::InvalidData(_)));

        #[cfg(unix)]
        {
            let real_git_dir = temp.path().join("external-git-dir");
            fs::create_dir_all(&real_git_dir).unwrap();
            let symlinked = temp.path().join("symlinked-git");
            fs::create_dir_all(&symlinked).unwrap();
            std::os::unix::fs::symlink(&real_git_dir, symlinked.join(".git")).unwrap();
            let err = has_standard_embedded_git(&symlinked)
                .expect_err(".git symlink must be rejected even when targeting a real dir");
            assert!(matches!(err, DomainError::InvalidData(_)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn clear_payload_removes_unix_symlinked_directory_without_deleting_target_contents() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let workdir = temp.path().join("ext");
        let outside_top = temp.path().join("outside-top");
        let outside_nested = temp.path().join("outside-nested");
        fs::create_dir_all(workdir.join(".git")).unwrap();
        fs::create_dir_all(workdir.join("nested")).unwrap();
        fs::create_dir_all(&outside_top).unwrap();
        fs::create_dir_all(&outside_nested).unwrap();

        fs::write(workdir.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
        fs::write(workdir.join("regular.txt"), b"remove-me").unwrap();
        fs::write(workdir.join("nested/sub.txt"), b"remove-sub").unwrap();
        fs::write(outside_top.join("important.txt"), b"keep-top").unwrap();
        fs::write(outside_nested.join("important.txt"), b"keep-nested").unwrap();

        let top_link = workdir.join("linked-dir");
        let nested_link = workdir.join("nested/inner-link");
        std::os::unix::fs::symlink(&outside_top, &top_link).unwrap();
        std::os::unix::fs::symlink(&outside_nested, &nested_link).unwrap();

        clear_payload(&workdir).expect("clear payload");

        assert_eq!(
            fs::read(workdir.join(".git/HEAD")).unwrap(),
            b"ref: refs/heads/main\n"
        );
        assert!(fs::symlink_metadata(&top_link).is_err());
        assert!(!workdir.join("regular.txt").exists());
        assert!(!workdir.join("nested").exists());
        assert_eq!(
            fs::read(outside_top.join("important.txt")).unwrap(),
            b"keep-top"
        );
        assert_eq!(
            fs::read(outside_nested.join("important.txt")).unwrap(),
            b"keep-nested"
        );
    }

    #[test]
    fn prepare_candidate_rejects_missing_corrupt_and_symlink_manifest() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repo = init_embedded(temp.path()).expect("init repository");

        // 1. Missing manifest.json
        let missing_manifest = write_commit(
            &repo,
            vec![blob_entry(
                &repo,
                "payload.txt",
                b"hello",
                gix::objs::tree::EntryKind::Blob,
            )],
        );
        let err = prepare_candidate(&repo, missing_manifest)
            .err()
            .expect("missing manifest must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("missing"), "got: {err}");

        // 2. Corrupt JSON syntax in manifest.json
        let corrupt_json = write_commit(
            &repo,
            vec![blob_entry(
                &repo,
                MANIFEST_PATH,
                b"{not valid json",
                gix::objs::tree::EntryKind::Blob,
            )],
        );
        let err = prepare_candidate(&repo, corrupt_json)
            .err()
            .expect("corrupt JSON manifest must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));

        // 3. Valid JSON that is not an object
        let non_object_json = write_commit(
            &repo,
            vec![blob_entry(
                &repo,
                MANIFEST_PATH,
                b"[1, 2, 3]",
                gix::objs::tree::EntryKind::Blob,
            )],
        );
        let err = prepare_candidate(&repo, non_object_json)
            .err()
            .expect("non-object JSON manifest must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));

        // 4. Symlink manifest.json
        let symlink_manifest = write_commit(
            &repo,
            vec![
                blob_entry(
                    &repo,
                    "real-manifest.json",
                    br#"{"display_name":"Fixture","version":"1.0.0","author":"Test"}"#,
                    gix::objs::tree::EntryKind::Blob,
                ),
                blob_entry(
                    &repo,
                    MANIFEST_PATH,
                    b"real-manifest.json",
                    gix::objs::tree::EntryKind::Link,
                ),
            ],
        );
        let err = prepare_candidate(&repo, symlink_manifest)
            .err()
            .expect("symlink manifest.json must be rejected");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("regular file"), "got: {err}");

        // 5. Directory (tree) at manifest.json
        let empty_tree = repo
            .write_object(&gix::objs::Tree {
                entries: Vec::new(),
            })
            .expect("write empty tree")
            .detach();
        let tree_manifest = write_commit(
            &repo,
            vec![gix::objs::tree::Entry {
                mode: gix::objs::tree::EntryKind::Tree.into(),
                filename: MANIFEST_PATH.into(),
                oid: empty_tree,
            }],
        );
        let err = prepare_candidate(&repo, tree_manifest)
            .err()
            .expect("directory manifest.json must be rejected");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("regular file"), "got: {err}");
    }

    #[test]
    fn read_managed_state_rejects_anomalous_head_and_remote_configurations() {
        let make_repo_with_commit = |root: &Path| {
            fs::create_dir_all(root).unwrap();
            let repo = init_embedded(root).expect("init embedded");
            let commit = write_commit(
                &repo,
                vec![blob_entry(
                    &repo,
                    MANIFEST_PATH,
                    br#"{"display_name":"Fixture","version":"1.0.0","author":"Test"}"#,
                    gix::objs::tree::EntryKind::Blob,
                )],
            );
            (repo, commit)
        };

        let temp = tempfile::tempdir().expect("create temp dir");

        // 1. Unborn HEAD
        let unborn_dir = temp.path().join("unborn");
        fs::create_dir_all(&unborn_dir).unwrap();
        let unborn_repo = init_embedded(&unborn_dir).unwrap();
        let err = read_managed_state(&unborn_repo).expect_err("unborn HEAD must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("unborn"), "got: {err}");

        // 2. Symbolic HEAD pointing outside refs/heads/
        let sym_tag_dir = temp.path().join("sym-tag");
        let (sym_tag_repo, commit) = make_repo_with_commit(&sym_tag_dir);
        apply_ref_edits(
            &sym_tag_repo,
            [
                ref_edit(
                    "refs/tags/v1",
                    Target::Object(commit),
                    PreviousValue::Any,
                    "create tag ref",
                )
                .unwrap(),
                ref_edit(
                    "HEAD",
                    Target::Symbolic("refs/tags/v1".try_into().unwrap()),
                    PreviousValue::Any,
                    "point HEAD to tag",
                )
                .unwrap(),
            ],
        )
        .unwrap();
        let err = read_managed_state(&sym_tag_repo).expect_err("non-branch HEAD must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("local branch"), "got: {err}");

        // 3. Branch with no fetch remote
        let no_remote_dir = temp.path().join("no-remote");
        let (no_remote_repo, commit) = make_repo_with_commit(&no_remote_dir);
        finalize_install_ref(
            &no_remote_repo,
            &ManagedRef::branch("main").unwrap(),
            commit,
        )
        .unwrap();
        let err = read_managed_state(&no_remote_repo).expect_err("missing fetch remote must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("no fetch remote"), "got: {err}");

        // 4. Branch tracking non-origin remote
        let non_origin_dir = temp.path().join("non-origin");
        let (non_origin_repo, commit) = make_repo_with_commit(&non_origin_dir);
        finalize_install_ref(
            &non_origin_repo,
            &ManagedRef::branch("main").unwrap(),
            commit,
        )
        .unwrap();
        update_config(&non_origin_repo, |config| {
            set_config(
                config,
                "remote",
                Some("upstream"),
                "url",
                "https://git.example.test/org/repo.git",
            )?;
            set_config(config, "branch", Some("main"), "remote", "upstream")?;
            set_config(config, "branch", Some("main"), "merge", "refs/heads/main")
        })
        .unwrap();
        let reopened = super::super::git_remote::open_embedded(&non_origin_dir).unwrap();
        let err = read_managed_state(&reopened).expect_err("non-origin remote must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("origin"), "got: {err}");

        // 5. Branch missing upstream merge ref
        let no_merge_dir = temp.path().join("no-merge");
        let (no_merge_repo, commit) = make_repo_with_commit(&no_merge_dir);
        finalize_install_ref(&no_merge_repo, &ManagedRef::branch("main").unwrap(), commit).unwrap();
        update_config(&no_merge_repo, |config| {
            set_config(
                config,
                "remote",
                Some(ORIGIN),
                "url",
                "https://git.example.test/org/repo.git",
            )?;
            set_config(config, "branch", Some("main"), "remote", ORIGIN)
        })
        .unwrap();
        let reopened = super::super::git_remote::open_embedded(&no_merge_dir).unwrap();
        let err = read_managed_state(&reopened).expect_err("missing merge ref must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("upstream merge ref"), "got: {err}");

        // 6. Branch name mismatching upstream origin branch
        let mismatch_dir = temp.path().join("branch-mismatch");
        let (mismatch_repo, commit) = make_repo_with_commit(&mismatch_dir);
        finalize_install_ref(
            &mismatch_repo,
            &ManagedRef::branch("local-branch").unwrap(),
            commit,
        )
        .unwrap();
        update_config(&mismatch_repo, |config| {
            set_config(
                config,
                "remote",
                Some(ORIGIN),
                "url",
                "https://git.example.test/org/repo.git",
            )?;
            set_config(config, "branch", Some("local-branch"), "remote", ORIGIN)?;
            set_config(
                config,
                "branch",
                Some("local-branch"),
                "merge",
                "refs/heads/main",
            )
        })
        .unwrap();
        let reopened = super::super::git_remote::open_embedded(&mismatch_dir).unwrap();
        let err = read_managed_state(&reopened).expect_err("mismatched local branch must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("must match"), "got: {err}");

        // 7. Invalid remote URL scheme (SSH / non-HTTP)
        let bad_url_dir = temp.path().join("bad-remote-url");
        let (bad_url_repo, commit) = make_repo_with_commit(&bad_url_dir);
        configure_install(
            &bad_url_repo,
            "git@github.com:org/repo.git",
            &ManagedRef::branch("main").unwrap(),
        )
        .unwrap();
        finalize_install_ref(&bad_url_repo, &ManagedRef::branch("main").unwrap(), commit).unwrap();
        let reopened = super::super::git_remote::open_embedded(&bad_url_dir).unwrap();
        let err = read_managed_state(&reopened).expect_err("disallowed remote URL must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));

        // 8. Detached HEAD with no exact tag fetch refspec
        let detached_no_tag_dir = temp.path().join("detached-no-tag");
        let (detached_no_tag_repo, commit) = make_repo_with_commit(&detached_no_tag_dir);
        configure_install(
            &detached_no_tag_repo,
            "https://git.example.test/org/repo.git",
            &ManagedRef::branch("main").unwrap(),
        )
        .unwrap();
        finalize_install_ref(
            &detached_no_tag_repo,
            &ManagedRef::tag("v1").unwrap(),
            commit,
        )
        .unwrap();
        let reopened = super::super::git_remote::open_embedded(&detached_no_tag_dir).unwrap();
        let err =
            read_managed_state(&reopened).expect_err("detached HEAD without tag refspec must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(
            err.to_string().contains("no exact tag fetch refspec"),
            "got: {err}"
        );

        // 9. Detached HEAD with ambiguous tag fetch refspecs
        let ambiguous_tag_dir = temp.path().join("detached-ambiguous-tag");
        let (ambiguous_tag_repo, commit) = make_repo_with_commit(&ambiguous_tag_dir);
        configure_install(
            &ambiguous_tag_repo,
            "https://git.example.test/org/repo.git",
            &ManagedRef::tag("v1").unwrap(),
        )
        .unwrap();
        finalize_install_ref(&ambiguous_tag_repo, &ManagedRef::tag("v1").unwrap(), commit).unwrap();
        let config_path = ambiguous_tag_dir.join(".git/config");
        let mut raw_config = fs::read_to_string(&config_path).unwrap();
        raw_config.push_str("\tfetch = +refs/tags/v2:refs/tags/v2\n");
        fs::write(&config_path, raw_config).unwrap();
        let reopened = super::super::git_remote::open_embedded(&ambiguous_tag_dir).unwrap();
        let err =
            read_managed_state(&reopened).expect_err("ambiguous detached tag refspecs must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));
        assert!(err.to_string().contains("ambiguous"), "got: {err}");

        // 10. Positive baseline: detached HEAD with exact single tag fetch refspec succeeds
        let valid_tag_dir = temp.path().join("detached-valid-tag");
        let (valid_tag_repo, commit) = make_repo_with_commit(&valid_tag_dir);
        let tag_ref = ManagedRef::tag("v1.0.0").unwrap();
        configure_install(
            &valid_tag_repo,
            "https://git.example.test/org/repo.git",
            &tag_ref,
        )
        .unwrap();
        finalize_install_ref(&valid_tag_repo, &tag_ref, commit).unwrap();
        let reopened = super::super::git_remote::open_embedded(&valid_tag_dir).unwrap();
        let state = read_managed_state(&reopened).expect("valid detached tag state");
        assert_eq!(state.selected, tag_ref);
        assert_eq!(state.deployed, commit);
    }
}
