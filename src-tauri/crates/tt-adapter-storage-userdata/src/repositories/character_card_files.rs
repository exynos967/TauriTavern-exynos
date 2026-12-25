use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tokio::fs;

use tt_adapter_storage_core::sqlite::{SqliteLibrary, query_optional, query_vec};
use tt_contracts::client_asset_paths::validate_path_segment;
use tt_contracts::observability::USER_VISIBLE_ERROR;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::filename::{sanitize_filename, truncate_utf8_bytes};
use tt_ports::repositories::sprite_repository::SpriteSet;

use crate::repositories::character_avatar_outbox::canonical_character_avatar;
use crate::repositories::file_sprite_repository::{
    delete_files, is_image_extension, sprite_name_of,
};
use crate::zipkit::{MediaArchive, StagedExtraction, run_blocking};

const EMBEDDED_URI_PREFIXES: [&str; 2] = ["embeded://", "embedded://"];
const GALLERY_VIDEO_EXTENSIONS: [&str; 9] = [
    "mp4", "avi", "mov", "wmv", "flv", "webm", "3gp", "mkv", "mpg",
];
const MAX_NAME_BYTES: usize = 200;

/// Derived from the card alone, so replacing or deleting it finds the same files.
#[derive(Default)]
pub(crate) struct CardFiles {
    folder_key: String,
    folders: [CardFolder; 3],
}

#[derive(Default)]
struct CardFolder {
    directory: PathBuf,
    holds_sprites: bool,
    files: BTreeMap<String, CardFile>,
}

struct CardFile {
    entry: String,
    file_name: String,
}

struct CardAsset {
    index: usize,
    kind: String,
    name: String,
    extension: String,
    entry: String,
}

pub(crate) struct PreparedCharxAssets {
    pub(crate) icon: Option<Vec<u8>>,
    pub(crate) files: CardFiles,
    pub(crate) staged: StagedExtraction,
    pub(crate) missing: Vec<String>,
}

fn embedded_assets(card: &JsonDocument) -> impl Iterator<Item = CardAsset> {
    let assets: Vec<Value> = card
        .get(&["data", "assets"])
        .ok()
        .flatten()
        .unwrap_or_default();
    assets.into_iter().enumerate().filter_map(|(index, asset)| {
        let field = |key| {
            asset
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
        };
        let entry = EMBEDDED_URI_PREFIXES
            .iter()
            .find_map(|prefix| field("uri").strip_prefix(prefix))?;
        Some(CardAsset {
            index,
            kind: field("type").to_lowercase(),
            name: field("name").to_string(),
            extension: field("ext").to_lowercase(),
            entry: entry.to_string(),
        })
    })
}

fn icon_entry(card: &JsonDocument) -> Option<String> {
    embedded_assets(card)
        .filter(|asset| asset.kind == "icon")
        .min_by_key(|icon| !icon.name.eq_ignore_ascii_case("main"))
        .map(|icon| icon.entry)
}

fn is_media_extension(extension: &str) -> bool {
    is_image_extension(extension) || GALLERY_VIDEO_EXTENSIONS.contains(&extension)
}

/// ASCII names give the same file names as in SillyTavern.
fn asset_name(name: &str, separator: &str) -> String {
    let name = match name.rsplit_once('.') {
        Some((stem, extension)) if is_media_extension(&extension.to_lowercase()) => stem,
        _ => name,
    };
    let name = name
        .to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(separator);
    sanitize_filename(truncate_utf8_bytes(&name, MAX_NAME_BYTES))
}

pub(crate) fn folder_key(character_name: &str) -> String {
    sanitize_filename(character_name).to_lowercase()
}

pub(crate) fn build_card_files(
    characters_dir: &Path,
    user_images_dir: &Path,
    card: &JsonDocument,
    character_name: &str,
) -> Result<CardFiles, DomainError> {
    let set = SpriteSet::parse(character_name)?;
    let gallery_folder = sanitize_filename(character_name);
    if !validate_path_segment(&gallery_folder) {
        return Err(DomainError::InvalidData(
            "Character name cannot be used as a gallery folder name".to_string(),
        ));
    }
    let sprites = characters_dir.join(set.relative_path());
    let gallery = user_images_dir.join(gallery_folder);
    let mut backgrounds = CardFolder::new(sprites.join("backgrounds"), true);
    let mut sprites = CardFolder::new(sprites, true);
    let mut gallery = CardFolder::new(gallery, false);
    for asset in embedded_assets(card) {
        let entry_extension = asset.entry.rsplit_once('.').map_or("", |(_, ext)| ext);
        let Some(extension) = [asset.extension, entry_extension.to_lowercase()]
            .into_iter()
            .find(|extension| is_media_extension(extension))
        else {
            continue;
        };
        let is_image = is_image_extension(&extension);
        let (folder, label, separator) = match asset.kind.as_str() {
            "icon" | "user_icon" => continue,
            "emotion" | "expression" if is_image => (&mut sprites, "sprite", "-"),
            "background" if is_image => (&mut backgrounds, "background", "_"),
            _ => (&mut gallery, "misc", "_"),
        };
        let mut name = asset_name(&asset.name, separator);
        if name.is_empty() {
            name = format!("{label}-{}", asset.index);
        }
        folder.add(asset.entry, &name, separator, &extension);
    }
    Ok(CardFiles {
        folder_key: folder_key(character_name),
        folders: [backgrounds, sprites, gallery],
    })
}

pub(crate) async fn read_charx_card_json(
    file_path: &Path,
) -> Result<(String, MediaArchive), DomainError> {
    let path = file_path.to_path_buf();
    let (card_bytes, archive) = run_blocking(move || {
        let mut archive = MediaArchive::open(&path)?;
        let index = archive
            .index_of("card.json")
            .ok_or_else(|| DomainError::InvalidData("The archive has no card.json".to_string()))?;
        Ok((archive.read(index)?, archive))
    })
    .await?;
    let card_json = String::from_utf8(card_bytes).map_err(|error| {
        DomainError::InvalidData(format!("Character card is not UTF-8 text: {error}"))
    })?;
    Ok((card_json, archive))
}

pub(crate) async fn stored_card_files(
    library: &Arc<SqliteLibrary>,
    characters_dir: &Path,
    user_images_dir: &Path,
    file_stem: &str,
) -> CardFiles {
    let avatar = canonical_character_avatar(file_stem);
    let read = async {
        let row: Option<(String, String)> = library
            .read_async(move |conn| {
                query_optional(
                    conn,
                    "SELECT full_card_json, name FROM characters WHERE avatar = ?1",
                    [&avatar],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                    "Load stored character card for card files",
                )
            })
            .await?;
        let Some((full_card_json, name)) = row else {
            return Ok(CardFiles::default());
        };
        let card = JsonDocument::parse(full_card_json.as_bytes())
            .map_err(|error| DomainError::InvalidData(error.to_string()))?;
        build_card_files(characters_dir, user_images_dir, &card, &name)
    };
    read.await.unwrap_or_else(|error| {
        tracing::warn!("Cannot tell which files belong to card '{file_stem}': {error}");
        CardFiles::default()
    })
}

/// Validates and stages all CHARX asset entries into sibling temporary files before SQLite
/// commits, so archive corruption or SQLite errors never mutate existing target files.
pub(crate) async fn stage_charx_assets(
    mut archive: MediaArchive,
    characters_dir: &Path,
    user_images_dir: &Path,
    character_name: &str,
    card: &JsonDocument,
) -> Result<PreparedCharxAssets, DomainError> {
    let mut files = build_card_files(characters_dir, user_images_dir, card, character_name)
        .unwrap_or_else(|error| {
            tracing::error!(
                target: USER_VISIBLE_ERROR,
                "The files of character '{}' cannot be stored: {}",
                character_name,
                error
            );
            CardFiles::default()
        });

    let mut missing = files.forget_missing(&archive);
    let icon = icon_entry(card);
    let icon_index = icon.as_deref().and_then(|entry| archive.index_of(entry));
    if icon_index.is_none() {
        missing.extend(icon);
    }

    let (icon, files, staged) = run_blocking(move || {
        let icon = icon_index.map(|index| archive.read(index)).transpose()?;
        let staged = files.stage(&mut archive)?;
        Ok((icon, files, staged))
    })
    .await?;

    Ok(PreparedCharxAssets {
        icon,
        files,
        staged,
        missing,
    })
}

pub(crate) async fn delete_card_files(
    library: &Arc<SqliteLibrary>,
    card_files: CardFiles,
    file_stem: &str,
) -> Result<(), DomainError> {
    if card_files.is_empty() {
        return Ok(());
    }
    let avatar = canonical_character_avatar(file_stem);
    let other_names: Vec<String> = library
        .read_async(move |conn| {
            query_vec(
                conn,
                "SELECT name FROM characters WHERE avatar != ?1",
                [&avatar],
                |r| r.get::<_, String>(0),
                [
                    "Prepare other character names for card file cleanup",
                    "Query other character names for card file cleanup",
                    "Read other character name for card file cleanup",
                ],
            )
        })
        .await?;
    let is_shared = other_names
        .iter()
        .any(|other_name| folder_key(other_name) == card_files.folder_key);
    if is_shared {
        return Ok(());
    }
    card_files.delete().await
}

impl CardFiles {
    pub(crate) fn is_empty(&self) -> bool {
        self.folders.iter().all(|folder| folder.files.is_empty())
    }

    pub(crate) fn forget_files_of(&mut self, other: &Self) {
        if self.folder_key != other.folder_key {
            return;
        }
        for (folder, other) in self.folders.iter_mut().zip(&other.folders) {
            if !folder
                .directory
                .to_string_lossy()
                .eq_ignore_ascii_case(&other.directory.to_string_lossy())
            {
                continue;
            }
            folder
                .files
                .retain(|identity, _| !other.files.contains_key(identity));
        }
    }

    fn forget_missing(&mut self, archive: &MediaArchive) -> Vec<String> {
        self.folders
            .iter_mut()
            .flat_map(|folder| {
                folder
                    .files
                    .extract_if(.., |_, file| archive.index_of(&file.entry).is_none())
            })
            .map(|(_, file)| file.entry)
            .collect()
    }

    fn stage(&self, archive: &mut MediaArchive) -> Result<StagedExtraction, DomainError> {
        let mut files = Vec::new();
        for folder in &self.folders {
            for file in folder.files.values() {
                if let Some(index) = archive.index_of(&file.entry) {
                    files.push((index, folder.directory.join(&file.file_name)));
                }
            }
        }
        archive.stage(&files)
    }

    pub(crate) async fn delete_other_formats(&self) -> Result<(), DomainError> {
        for folder in &self.folders {
            folder.delete_other_formats().await?;
        }
        Ok(())
    }

    async fn delete(&self) -> Result<(), DomainError> {
        let mut result = Ok(());
        for folder in &self.folders {
            result = result.and(folder.delete().await);
        }
        result
    }
}

impl CardFolder {
    fn new(directory: PathBuf, holds_sprites: bool) -> Self {
        Self {
            directory,
            holds_sprites,
            files: BTreeMap::new(),
        }
    }

    /// The gallery also holds the user's own pictures.
    fn identity<'a>(&self, file_name: &'a str) -> &'a str {
        if self.holds_sprites {
            sprite_name_of(file_name)
        } else {
            file_name
        }
    }

    fn add(&mut self, entry: String, name: &str, separator: &str, extension: &str) {
        let mut file_name = format!("{name}.{extension}");
        let mut number = 0;
        while self.files.contains_key(self.identity(&file_name)) {
            number += 1;
            file_name = format!("{name}{separator}{number}.{extension}");
        }
        let identity = self.identity(&file_name).to_string();
        self.files.insert(identity, CardFile { entry, file_name });
    }

    async fn delete_other_formats(&self) -> Result<(), DomainError> {
        delete_files(&self.directory, |file| {
            self.files
                .get(self.identity(file))
                .is_some_and(|new| new.file_name != file)
        })
        .await
    }

    async fn delete(&self) -> Result<(), DomainError> {
        let result = delete_files(&self.directory, |file| {
            self.files.contains_key(self.identity(file))
        })
        .await;
        let _ = fs::remove_dir(&self.directory).await;
        result
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use tt_adapter_storage_core::sqlite::rusqlite::params;

    use super::*;

    fn doc(value: Value) -> JsonDocument {
        JsonDocument::parse(value.to_string().as_bytes()).expect("valid json doc")
    }

    #[test]
    fn icon_entry_prefers_main_case_insensitively_and_supports_both_embedded_prefixes() {
        let card = doc(json!({
            "data": {
                "assets": [
                    { "type": "icon", "name": "alt", "ext": "png", "uri": "embeded://alt.png" },
                    { "type": "icon", "name": "MAIN", "ext": "png", "uri": "embedded://main.png" }
                ]
            }
        }));
        assert_eq!(icon_entry(&card).as_deref(), Some("main.png"));

        let no_main = doc(json!({
            "data": {
                "assets": [
                    { "type": "icon", "name": "first", "ext": "png", "uri": "embeded://first.png" },
                    { "type": "icon", "name": "second", "ext": "png", "uri": "embeded://second.png" }
                ]
            }
        }));
        assert_eq!(icon_entry(&no_main).as_deref(), Some("first.png"));

        let ignored_non_embedded = doc(json!({
            "data": {
                "assets": [
                    { "type": "icon", "name": "main", "ext": "png", "uri": "__asset:0" }
                ]
            }
        }));
        assert_eq!(icon_entry(&ignored_non_embedded), None);
    }

    #[test]
    fn build_card_files_routes_deduplicates_truncates_and_rejects_invalid_folder_names() {
        let chars_dir = Path::new("/tmp/characters");
        let images_dir = Path::new("/tmp/user/images");
        let long_name = "中".repeat(100);
        let card = doc(json!({
            "data": {
                "assets": [
                    { "type": "icon", "name": "main", "ext": "png", "uri": "embeded://icon.png" },
                    { "type": "user_icon", "name": "user", "ext": "png", "uri": "embeded://user.png" },
                    { "type": "expression", "name": "Happy Face.png", "ext": "png", "uri": "embeded://1.png" },
                    { "type": "emotion", "name": "happy face", "ext": "webp", "uri": "embeded://2.webp" },
                    { "type": "background", "name": "Rainy Night", "ext": "jpg", "uri": "embeded://bg.jpg" },
                    { "type": "x-risu-asset", "name": "../?", "ext": "mp4", "uri": "embedded://clip.mp4" },
                    { "type": "x-risu-asset", "name": long_name, "ext": "png", "uri": "embeded://long.png" },
                    { "type": "x-risu-asset", "name": "audio", "ext": "mp3", "uri": "embeded://audio.mp3" }
                ]
            }
        }));

        let built = build_card_files(chars_dir, images_dir, &card, "Alice?").expect("build");
        assert_eq!(built.folder_key, "alice");

        let [backgrounds, sprites, gallery] = &built.folders;
        assert_eq!(
            backgrounds.directory,
            chars_dir.join("Alice").join("backgrounds")
        );
        assert_eq!(
            backgrounds
                .files
                .values()
                .map(|f| f.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["rainy_night.jpg"]
        );

        assert_eq!(sprites.directory, chars_dir.join("Alice"));
        assert_eq!(
            sprites
                .files
                .values()
                .map(|f| f.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["happy-face.png", "happy-face-1.webp"]
        );

        assert_eq!(gallery.directory, images_dir.join("Alice"));
        let gallery_names: Vec<&str> = gallery
            .files
            .values()
            .map(|f| f.file_name.as_str())
            .collect();
        assert_eq!(gallery_names.len(), 2);
        assert!(gallery_names.contains(&"misc-5.mp4"));
        let truncated_entry = gallery_names
            .iter()
            .find(|name| name.ends_with(".png"))
            .expect("truncated png entry");
        let stem = truncated_entry.strip_suffix(".png").unwrap();
        assert!(stem.len() <= MAX_NAME_BYTES);
        assert!(!stem.is_empty());

        // Invalid folder names must fail cleanly instead of targeting root dirs.
        assert!(build_card_files(chars_dir, images_dir, &card, "???").is_err());
        assert!(build_card_files(chars_dir, images_dir, &card, "CO/N").is_err());
    }

    #[tokio::test]
    async fn sqlite_stored_card_files_and_shared_folder_delete_check() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let chars_dir = temp.path().join("default-user/characters");
        let images_dir = temp.path().join("default-user/user/images");

        let card_json = json!({
            "spec": "chara_card_v3",
            "spec_version": "3.0",
            "name": "Alice",
            "data": {
                "name": "Alice",
                "assets": [
                    { "type": "emotion", "name": "joy", "ext": "png", "uri": "embeded://joy.png" },
                    { "type": "x-risu-asset", "name": "pic", "ext": "webp", "uri": "embeded://pic.webp" }
                ]
            }
        })
        .to_string();

        // Seed two characters sharing sanitized folder_key ("alice"): "Alice" and "Alice?".
        let card_json_clone = card_json.clone();
        lib.write_async(move |conn| {
            for (avatar, name) in [("Alice.png", "Alice"), ("Alice_copy.png", "Alice?")] {
                conn.execute(
                    "INSERT INTO characters (
                        avatar, name, chat_stem, shallow_json, full_card_json,
                        png_size, png_mtime_ms, png_ctime_ms, updated_at_ms, revision
                     ) VALUES (?1, ?2, NULL, '{}', ?3, 1, 1, 1, 1, 1)",
                    params![avatar, name, card_json_clone],
                )
                .expect("insert character row");
            }
            Ok(())
        })
        .await
        .expect("seed rows");

        let sprite_path = chars_dir.join("Alice/joy.png");
        let gallery_path = images_dir.join("Alice/pic.webp");
        let own_path = images_dir.join("Alice/own.jpg");
        std::fs::create_dir_all(sprite_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(gallery_path.parent().unwrap()).unwrap();
        std::fs::write(&sprite_path, b"joy").unwrap();
        std::fs::write(&gallery_path, b"pic").unwrap();
        std::fs::write(&own_path, b"own").unwrap();

        let files = stored_card_files(&lib, &chars_dir, &images_dir, "Alice").await;
        assert!(!files.is_empty());

        // While "Alice_copy.png" (name "Alice?") still exists in SQLite, folder_key is shared.
        delete_card_files(&lib, files, "Alice")
            .await
            .expect("shared delete check");
        assert!(sprite_path.exists());
        assert!(gallery_path.exists());

        // Remove the second row; now Alice is the sole owner so card assets are deleted while
        // user's own gallery image stays untouched.
        lib.write_async(|conn| {
            conn.execute("DELETE FROM characters WHERE avatar = 'Alice_copy.png'", [])
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        let files = stored_card_files(&lib, &chars_dir, &images_dir, "Alice").await;
        delete_card_files(&lib, files, "Alice")
            .await
            .expect("unshared delete");
        assert!(!sprite_path.exists());
        assert!(!chars_dir.join("Alice").exists());
        assert!(!gallery_path.exists());
        assert!(own_path.exists());
    }

    #[test]
    fn forget_files_of_checks_each_folder_directory_not_only_flat_folder_key() {
        let temp = tempfile::tempdir().expect("tempdir");
        let chars_dir = temp.path().join("characters");
        let images_dir = temp.path().join("user/images");
        let card = serde_json::json!({
            "spec": "chara_card_v3",
            "data": {
                "name": "Alice/Bob",
                "assets": [
                    { "type": "emotion", "uri": "embeded://joy.png", "name": "joy", "ext": "png" },
                    { "type": "user_image", "uri": "embeded://pic.webp", "name": "pic", "ext": "webp" }
                ]
            }
        });
        let other_card = serde_json::json!({
            "spec": "chara_card_v3",
            "data": {
                "name": "AliceBob",
                "assets": [
                    { "type": "emotion", "uri": "embeded://joy.png", "name": "joy", "ext": "png" },
                    { "type": "user_image", "uri": "embeded://pic.webp", "name": "pic", "ext": "webp" }
                ]
            }
        });

        let slash_doc = JsonDocument::parse(card.to_string().as_bytes()).expect("slash doc");
        let flat_doc = JsonDocument::parse(other_card.to_string().as_bytes()).expect("flat doc");
        let mut slash =
            build_card_files(&chars_dir, &images_dir, &slash_doc, "Alice/Bob").expect("slash");
        let flat = build_card_files(&chars_dir, &images_dir, &flat_doc, "AliceBob").expect("flat");

        // Same flat folder_key (`alicebob`), different sprite directory (`Alice/Bob` vs `AliceBob`).
        assert_eq!(slash.folder_key, flat.folder_key);
        slash.forget_files_of(&flat);

        // Sprite under `characters/Alice/Bob` MUST remain slated for deletion, while shared
        // gallery file under `user/images/AliceBob` IS retained/forgotten.
        assert!(
            slash.folders[1].files.contains_key("joy"),
            "different sprite directory must not be forgotten"
        );
        assert!(
            !slash.folders[2].files.contains_key("pic"),
            "same gallery directory file should be forgotten"
        );
    }
}
