use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::Deserialize;
use tt_domain::errors::DomainError;
use tt_domain::models::filename::sanitize_filename;

use crate::sqlite::migration::{
    existing_dir, existing_file, probe_path_metadata, read_dir_entries_sorted,
};

const CHAT_ALIAS_VERSION: u32 = 1;

#[derive(Clone, Debug, Deserialize)]
struct ChatAliasEntry {
    dir: String,
}

#[derive(Clone, Debug, Deserialize)]
struct ChatAliasFile {
    version: u32,
    #[serde(default)]
    aliases: BTreeMap<String, ChatAliasEntry>,
}

/// Normalizes a character stem into the canonical chat owner key used by both
/// `SqliteChatRepository` and `SqliteCharacterRepository`.
pub fn sanitize_chat_dir_key(value: &str, fallback: &str) -> String {
    let sanitized = sanitize_filename(value);
    if sanitized.is_empty() {
        fallback.to_string()
    } else {
        sanitized
    }
}

/// Resolves legacy character chat directory names under `<source_root>/default-user/chats/`
/// to their canonical `owner_key` per `docs/CurrentState/CharacterIdentityContract.md`.
///
/// Consumes `<source_root>/default-user/user/cache/chat_aliases_v1.json` (validating
/// version and ownership against `characters/*.png`) and runs safe legacy discovery for
/// unaliased character cards whose canonical chat directory does not exist.
///
/// Returns `(dir_name -> canonical_owner_key, aliases_file_consumed)`.
pub type LegacyChatDirOwnerResolution = (BTreeMap<String, String>, Option<Vec<u8>>);

pub fn resolve_legacy_chat_dir_owner_map(
    source_root: &Path,
) -> Result<LegacyChatDirOwnerResolution, DomainError> {
    let default_user = source_root.join("default-user");
    let chats_dir = default_user.join("chats");
    let characters_dir = default_user.join("characters");
    let aliases_path = default_user
        .join("user")
        .join("cache")
        .join("chat_aliases_v1.json");

    let mut dir_to_owner = BTreeMap::<String, String>::new();
    let mut aliased_owners = BTreeSet::<String>::new();
    let mut aliases_raw_bytes: Option<Vec<u8>> = None;

    if existing_file(&aliases_path)? {
        let bytes = fs::read(&aliases_path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read chat alias file {}: {}",
                aliases_path.display(),
                error
            ))
        })?;
        let file: ChatAliasFile = serde_json::from_slice(&bytes).map_err(|error| {
            DomainError::InvalidData(format!(
                "Failed to parse chat alias file {}: {}",
                aliases_path.display(),
                error
            ))
        })?;
        if file.version != CHAT_ALIAS_VERSION {
            return Err(DomainError::InvalidData(format!(
                "Unsupported chat alias file version {} in {}",
                file.version,
                aliases_path.display()
            )));
        }
        aliases_raw_bytes = Some(bytes);

        for (raw_owner_key, entry) in file.aliases {
            let canonical_owner = sanitize_chat_dir_key(&raw_owner_key, "");
            if canonical_owner.is_empty() {
                return Err(DomainError::InvalidData(format!(
                    "Invalid empty character owner key '{}' in chat_aliases_v1.json",
                    raw_owner_key
                )));
            }
            if !is_valid_single_dir_name(&entry.dir) {
                return Err(DomainError::InvalidData(format!(
                    "Invalid chat alias target directory '{}' for '{}'",
                    entry.dir, canonical_owner
                )));
            }

            let target_chat_dir = chats_dir.join(&entry.dir);
            if !existing_dir(&target_chat_dir)? {
                // Stale alias whose physical directory no longer exists.
                continue;
            }

            if entry.dir != canonical_owner {
                let conflicting_character = characters_dir.join(format!("{}.png", entry.dir));
                if existing_file(&conflicting_character)? {
                    return Err(DomainError::InvalidData(format!(
                        "Chat alias '{}' -> '{}' conflicts with existing character '{}.png'",
                        canonical_owner, entry.dir, entry.dir
                    )));
                }
            }

            if let Some(existing_owner) = dir_to_owner.get(&entry.dir)
                && existing_owner != &canonical_owner
            {
                return Err(DomainError::InvalidData(format!(
                    "Conflicting chat alias directory '{}': mapped to both '{}' and '{}'",
                    entry.dir, existing_owner, canonical_owner
                )));
            }

            dir_to_owner.insert(entry.dir, canonical_owner.clone());
            aliased_owners.insert(canonical_owner);
        }
    }

    // Safe legacy discovery for character cards that do not yet have a persisted alias entry.
    if existing_dir(&characters_dir)? && existing_dir(&chats_dir)? {
        for png_path in read_dir_entries_sorted(&characters_dir)? {
            let Some(meta) = probe_path_metadata(&png_path)? else {
                continue;
            };
            if !meta.is_file()
                || !png_path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
            {
                continue;
            }
            let Some(stem) = png_path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let canonical_owner = sanitize_chat_dir_key(stem, "");
            if canonical_owner.is_empty() || aliased_owners.contains(&canonical_owner) {
                continue;
            }
            if existing_dir(&chats_dir.join(&canonical_owner))? {
                continue;
            }

            let mut matches = Vec::new();
            for candidate_key in legacy_chat_dir_candidate_keys(&canonical_owner) {
                if candidate_key == canonical_owner {
                    continue;
                }
                if existing_file(&characters_dir.join(format!("{candidate_key}.png")))? {
                    continue;
                }
                let candidate_dir = chats_dir.join(&candidate_key);
                if existing_dir(&candidate_dir)? && dir_has_jsonl_sync(&candidate_dir)? {
                    matches.push(candidate_key);
                }
            }

            match matches.len() {
                0 => {}
                1 => {
                    let legacy_dir = matches.remove(0);
                    if let Some(other_owner) = dir_to_owner.get(&legacy_dir)
                        && other_owner != &canonical_owner
                    {
                        return Err(DomainError::InvalidData(format!(
                            "Legacy chat directory '{}' is already mapped to '{}', cannot map to '{}'",
                            legacy_dir, other_owner, canonical_owner
                        )));
                    }
                    dir_to_owner.insert(legacy_dir, canonical_owner);
                }
                _ => {
                    return Err(DomainError::InvalidData(format!(
                        "Ambiguous legacy chat directories for '{}': {}",
                        canonical_owner,
                        matches.join(", ")
                    )));
                }
            }
        }
    }

    Ok((dir_to_owner, aliases_raw_bytes))
}

fn is_valid_single_dir_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && name != ".."
}

fn dir_has_jsonl_sync(dir: &Path) -> Result<bool, DomainError> {
    for path in read_dir_entries_sorted(dir)? {
        let Some(meta) = probe_path_metadata(&path)? else {
            continue;
        };
        if meta.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn legacy_chat_dir_candidate_keys(canonical_key: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    push_legacy_candidate(&mut candidates, canonical_key.trim());

    let raw_without_fragment = strip_query_or_hash(canonical_key);
    push_legacy_candidate(&mut candidates, raw_without_fragment);

    if let Some(decoded) = percent_decode_utf8(canonical_key) {
        let decoded_without_fragment = strip_query_or_hash(&decoded);
        push_legacy_candidate(&mut candidates, decoded_without_fragment);
        push_legacy_candidate(&mut candidates, legacy_basename(decoded_without_fragment));
    }

    let mut unique = Vec::new();
    for candidate in candidates {
        let sanitized = sanitize_chat_dir_key(&candidate, "");
        if !sanitized.is_empty() && sanitized != canonical_key && !unique.contains(&sanitized) {
            unique.push(sanitized);
        }
    }
    unique
}

fn push_legacy_candidate(candidates: &mut Vec<String>, candidate: &str) {
    if !candidate.is_empty() {
        candidates.push(candidate.to_string());
    }
}

fn strip_query_or_hash(value: &str) -> &str {
    value
        .split_once(['?', '#'])
        .map(|(head, _)| head)
        .unwrap_or(value)
}

fn legacy_basename(value: &str) -> &str {
    value
        .rsplit_once(['/', '\\'])
        .map(|(_, tail)| tail)
        .unwrap_or(value)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_alias_file(root: &Path, json: &str) {
        let path = root.join("default-user/user/cache/chat_aliases_v1.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, json).unwrap();
    }

    fn create_chat_file(root: &Path, dir: &str, file: &str) {
        let dir_path = root.join("default-user/chats").join(dir);
        fs::create_dir_all(&dir_path).unwrap();
        fs::write(dir_path.join(file), "{}\n").unwrap();
    }

    fn create_character_card(root: &Path, stem: &str) {
        let chars_dir = root.join("default-user/characters");
        fs::create_dir_all(&chars_dir).unwrap();
        fs::write(chars_dir.join(format!("{stem}.png")), b"png").unwrap();
    }

    #[test]
    fn alias_file_rejection_matrix_and_stale_alias_handling() {
        // Invalid JSON
        {
            let temp = tempfile::tempdir().unwrap();
            write_alias_file(temp.path(), "{not-json");
            let err = resolve_legacy_chat_dir_owner_map(temp.path()).unwrap_err();
            assert!(matches!(err, DomainError::InvalidData(_)), "got: {err:?}");
        }

        // Unsupported version
        for bad_version in [0u32, 2u32] {
            let temp = tempfile::tempdir().unwrap();
            write_alias_file(
                temp.path(),
                &format!(r#"{{"version":{bad_version},"aliases":{{}}}}"#),
            );
            let err = resolve_legacy_chat_dir_owner_map(temp.path()).unwrap_err();
            assert!(matches!(err, DomainError::InvalidData(_)), "got: {err:?}");
        }

        // Empty canonical owner name (literal empty or sanitizes to empty)
        for bad_owner in ["", "...", "///"] {
            let temp = tempfile::tempdir().unwrap();
            create_chat_file(temp.path(), "Alice", "c1.jsonl");
            write_alias_file(
                temp.path(),
                &serde_json::json!({
                    "version": 1,
                    "aliases": { bad_owner: { "dir": "Alice" } }
                })
                .to_string(),
            );
            let err = resolve_legacy_chat_dir_owner_map(temp.path()).unwrap_err();
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "owner {bad_owner:?} should fail, got: {err:?}"
            );
        }

        // Invalid single-segment dir names
        for bad_dir in ["", "..", ".", ".hidden", "a/b", r"a\b", "a\0b"] {
            let temp = tempfile::tempdir().unwrap();
            write_alias_file(
                temp.path(),
                &serde_json::json!({
                    "version": 1,
                    "aliases": { "Alice#1": { "dir": bad_dir } }
                })
                .to_string(),
            );
            let err = resolve_legacy_chat_dir_owner_map(temp.path()).unwrap_err();
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "dir {bad_dir:?} should fail, got: {err:?}"
            );
        }

        // Two characters mapping to the same physical directory
        {
            let temp = tempfile::tempdir().unwrap();
            create_chat_file(temp.path(), "Shared", "c1.jsonl");
            write_alias_file(
                temp.path(),
                r#"{"version":1,"aliases":{"Alice#1":{"dir":"Shared"},"Alice#2":{"dir":"Shared"}}}"#,
            );
            let err = resolve_legacy_chat_dir_owner_map(temp.path()).unwrap_err();
            assert!(matches!(err, DomainError::InvalidData(_)), "got: {err:?}");
        }

        // Stale alias pointing to non-existent directory is silently ignored; self-alias allowed
        {
            let temp = tempfile::tempdir().unwrap();
            create_character_card(temp.path(), "Alice");
            create_character_card(temp.path(), "Ghost");
            create_chat_file(temp.path(), "Alice", "c1.jsonl");
            let raw = r#"{"version":1,"aliases":{"Alice":{"dir":"Alice"},"Ghost#1":{"dir":"Ghost"},"Ghost#2":{"dir":"Ghost"}}}"#;
            write_alias_file(temp.path(), raw);

            let (map, consumed) =
                resolve_legacy_chat_dir_owner_map(temp.path()).expect("stale aliases ignored");
            assert_eq!(map.get("Alice").map(String::as_str), Some("Alice"));
            assert!(!map.contains_key("Ghost"));
            assert_eq!(consumed.as_deref(), Some(raw.as_bytes()));
        }
    }

    #[test]
    fn legacy_unaliased_discovery_handles_encoded_query_hash_and_skips_invalid_candidates() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        // 1. Percent-encoded character card discovers decoded directory with .jsonl
        create_character_card(root, "Alice%20One");
        create_chat_file(root, "Alice One", "chat1.jsonl");

        // 2. `#hash` suffix discovers stripped prefix directory with .jsonl
        create_character_card(root, "Bob#v2");
        create_chat_file(root, "Bob", "chat1.jsonl");

        // 3. Percent-encoded `?query` suffix discovers stripped prefix directory with .jsonl
        create_character_card(root, "Carol%3Fv%3D1");
        create_chat_file(root, "Carol", "chat1.jsonl");

        // 4. Candidate dir WITHOUT any .jsonl file is skipped
        create_character_card(root, "NoJsonl#1");
        let empty_candidate = root.join("default-user/chats/NoJsonl");
        fs::create_dir_all(&empty_candidate).unwrap();
        fs::write(empty_candidate.join("notes.txt"), "not a chat").unwrap();

        // 5. Candidate dir belonging to another `{candidate}.png` is skipped
        create_character_card(root, "Taken#1");
        create_character_card(root, "Taken");
        create_chat_file(root, "Taken", "chat1.jsonl");

        // 6. Character whose canonical directory already exists is skipped
        create_character_card(root, "HasCanonical#1");
        create_chat_file(root, "HasCanonical#1", "chat1.jsonl");
        create_chat_file(root, "HasCanonical", "chat2.jsonl");

        let (map, consumed) =
            resolve_legacy_chat_dir_owner_map(root).expect("legacy discovery succeeds");
        assert!(consumed.is_none());
        assert_eq!(
            map.get("Alice One").map(String::as_str),
            Some("Alice%20One")
        );
        assert_eq!(map.get("Bob").map(String::as_str), Some("Bob#v2"));
        assert_eq!(map.get("Carol").map(String::as_str), Some("Carol%3Fv%3D1"));
        assert!(!map.contains_key("NoJsonl"));
        assert!(!map.contains_key("Taken"));
        assert!(!map.contains_key("HasCanonical"));
    }

    #[test]
    fn legacy_discovery_fails_fast_on_ambiguous_or_conflicting_candidates() {
        // Single character matching >= 2 candidate legacy dirs
        {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            create_character_card(root, "Alice%20One#v2");
            create_chat_file(root, "Alice%20One", "a.jsonl");
            create_chat_file(root, "Alice One", "b.jsonl");

            let err = resolve_legacy_chat_dir_owner_map(root)
                .expect_err("multiple matching legacy dirs must fail fast");
            assert!(
                matches!(err, DomainError::InvalidData(ref m) if m.contains("Ambiguous")),
                "got: {err:?}"
            );
        }

        // Two distinct characters resolving to the same legacy dir
        {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            create_character_card(root, "Alice#1");
            create_character_card(root, "Alice#2");
            create_chat_file(root, "Alice", "a.jsonl");

            let err = resolve_legacy_chat_dir_owner_map(root)
                .expect_err("two characters matching one legacy dir must fail fast");
            assert!(
                matches!(err, DomainError::InvalidData(ref m) if m.contains("already mapped")),
                "got: {err:?}"
            );
        }
    }
}
