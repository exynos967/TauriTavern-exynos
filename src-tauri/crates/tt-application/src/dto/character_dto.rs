use super::avatar_image_dto::ImageCropDto;
use chrono::{SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tt_domain::models::character::Character;
use tt_ports::repositories::character_repository::{
    CharacterChat, CharacterCreateResult, CharacterCreateWarning,
};

/// Character response DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterDto {
    pub shallow: bool,
    pub name: String,
    pub description: String,
    pub personality: String,
    pub scenario: String,
    pub first_mes: String,
    pub mes_example: String,
    pub avatar: String,
    pub chat: String,
    pub creator: String,
    pub creator_notes: String,
    pub character_version: String,
    pub tags: Vec<String>,
    pub create_date: String,
    pub talkativeness: f64,
    pub fav: bool,
    pub chat_size: u64,
    pub data_size: u64,
    pub date_added: i64,
    pub date_last_chat: i64,
    pub alternate_greetings: Vec<String>,
    pub system_prompt: String,
    pub post_history_instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_book: Option<Box<RawValue>>,
    pub json_data: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterCreateWarningDto {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateCharacterWithAvatarResultDto {
    pub character: CharacterDto,
    pub warnings: Vec<CharacterCreateWarningDto>,
}

fn format_timestamp_millis(timestamp_millis: i64) -> Option<String> {
    Utc.timestamp_millis_opt(timestamp_millis)
        .single()
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
}

impl From<CharacterCreateWarning> for CharacterCreateWarningDto {
    fn from(warning: CharacterCreateWarning) -> Self {
        Self {
            code: warning.code,
            message: warning.message,
        }
    }
}

impl From<CharacterCreateResult> for CreateCharacterWithAvatarResultDto {
    fn from(result: CharacterCreateResult) -> Self {
        Self {
            character: CharacterDto::from(result.character),
            warnings: result.warnings.into_iter().map(Into::into).collect(),
        }
    }
}

/// Character creation DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateCharacterDto {
    pub card_json: String,
    pub file_name: Option<String>,
    pub primary_lorebook: Option<String>,
}

/// Raw character card update DTO used by upstream-compatible HTTP routes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCharacterCardDataDto {
    pub card_json: String,
    pub avatar_path: Option<String>,
    pub crop: Option<ImageCropDto>,
    #[serde(default)]
    pub materialize_primary_lorebook: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdoptCharacterLorebookDto {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CharacterLorebookAdoptionDto {
    None,
    Linked {
        world: String,
        previous: String,
        created: bool,
        updated: bool,
    },
    Decision {
        world: String,
        target: String,
        can_update: bool,
        token: String,
    },
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CharacterLorebookAdoptionChoice {
    Adopt,
    Update,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveCharacterLorebookAdoptionDto {
    pub name: String,
    pub choice: CharacterLorebookAdoptionChoice,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportCharacterResultDto {
    pub character: CharacterDto,
    pub lorebook: CharacterLorebookAdoptionDto,
}

/// Raw character card merge DTO used by upstream-compatible HTTP routes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeCharacterCardDataDto {
    pub update_json: String,
}

/// Bulk character card merge filter DTO used by upstream-compatible HTTP routes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkMergeCharacterCardDataFilterDto {
    pub path: String,
}

/// Bulk character card merge DTO used by upstream-compatible HTTP routes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkMergeCharacterCardDataDto {
    #[serde(default)]
    pub avatars: Vec<String>,
    pub data_json: String,
    pub filter: Option<BulkMergeCharacterCardDataFilterDto>,
}

/// Bulk character card merge result DTO.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BulkMergeCharacterCardDataResultDto {
    pub updated: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
}

/// Character rename DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameCharacterDto {
    pub old_name: String,
    pub new_name: String,
}

/// Character duplicate DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateCharacterDto {
    pub name: String,
}

/// Character import DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportCharacterDto {
    pub file_path: String,
    pub preserve_file_name: Option<String>,
}

/// Existing character replacement DTO. `name` is the exact storage stem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplaceCharacterDto {
    pub file_path: String,
    pub name: String,
}

/// Character export content DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportCharacterContentDto {
    pub name: String,
    pub format: String,
}

/// Character export content response DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportCharacterContentResultDto {
    pub data: Vec<u8>,
}

/// Character avatar update DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateAvatarDto {
    pub name: String,
    pub avatar_path: String,
    pub crop: Option<ImageCropDto>,
}

/// Character creation with avatar DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateWithAvatarDto {
    pub character: CreateCharacterDto,
    pub avatar_path: Option<String>,
    pub crop: Option<ImageCropDto>,
}

/// Character chat DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharacterChatDto {
    pub file_name: String,
    pub file_size: String,
    pub chat_items: usize,
    pub last_message: String,
    pub last_message_date: i64,
}

/// Character delete DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteCharacterDto {
    pub name: String,
    pub delete_chats: bool,
}

/// Character chats request DTO
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetCharacterChatsDto {
    pub name: String,
    pub simple: bool,
}

/// Convert from domain model to DTO
impl From<Character> for CharacterDto {
    fn from(character: Character) -> Self {
        let Character {
            shallow,
            name,
            description,
            personality,
            scenario,
            first_mes,
            mes_example,
            avatar,
            chat,
            creator,
            creator_notes,
            character_version,
            tags,
            create_date,
            talkativeness,
            fav,
            chat_size,
            data_size,
            date_added,
            date_last_chat,
            json_data,
            has_raw_spec,
            data,
            ..
        } = character;

        let create_date = if create_date.trim().is_empty() && date_added > 0 {
            format_timestamp_millis(date_added).unwrap_or(create_date)
        } else {
            create_date
        };

        // V2/V3 cards with raw `json_data` are normalized authoritatively from `json_data` on the
        // frontend; omitting duplicated heavy text, extensions and embedded character_book halves
        // IPC payload and serialization cost while keeping shallow and V1 projections intact.
        if !shallow && has_raw_spec && json_data.is_some() {
            return Self {
                shallow,
                name,
                description: String::new(),
                personality: String::new(),
                scenario: String::new(),
                first_mes: String::new(),
                mes_example: String::new(),
                avatar,
                chat,
                creator,
                creator_notes,
                character_version,
                tags,
                create_date,
                talkativeness,
                fav,
                chat_size,
                data_size,
                date_added,
                date_last_chat,
                alternate_greetings: Vec::new(),
                system_prompt: String::new(),
                post_history_instructions: String::new(),
                extensions: None,
                character_book: None,
                json_data,
            };
        }

        let extensions = if shallow {
            Some(serde_json::json!({
                "talkativeness": data.extensions.talkativeness(),
                "fav": data.extensions.fav(),
                "world": data.extensions.world(),
            }))
        } else {
            Some(
                serde_json::to_value(&data.extensions)
                    .expect("CharacterExtensions serialization should not fail"),
            )
        };

        Self {
            shallow,
            name,
            description,
            personality,
            scenario,
            first_mes,
            mes_example,
            avatar,
            chat,
            creator,
            creator_notes,
            character_version,
            tags,
            create_date,
            talkativeness,
            fav,
            chat_size,
            data_size,
            date_added,
            date_last_chat,
            alternate_greetings: data.alternate_greetings,
            system_prompt: data.system_prompt,
            post_history_instructions: data.post_history_instructions,
            extensions,
            character_book: data.character_book,
            json_data,
        }
    }
}

impl CharacterDto {
    /// Serialize a borrowed `Character` into the exact JSON wire format of `CharacterDto`
    /// without cloning heavy card fields.
    pub fn serialize_from_ref(character: &Character) -> Result<String, serde_json::Error> {
        let create_date = if character.create_date.trim().is_empty() && character.date_added > 0 {
            format_timestamp_millis(character.date_added)
                .unwrap_or_else(|| character.create_date.clone())
        } else {
            character.create_date.clone()
        };

        if !character.shallow && character.has_raw_spec && character.json_data.is_some() {
            #[derive(Serialize)]
            struct CompactCharacterDtoRef<'a> {
                shallow: bool,
                name: &'a str,
                description: &'static str,
                personality: &'static str,
                scenario: &'static str,
                first_mes: &'static str,
                mes_example: &'static str,
                avatar: &'a str,
                chat: &'a str,
                creator: &'a str,
                creator_notes: &'a str,
                character_version: &'a str,
                tags: &'a [String],
                create_date: &'a str,
                talkativeness: f64,
                fav: bool,
                chat_size: u64,
                data_size: u64,
                date_added: i64,
                date_last_chat: i64,
                alternate_greetings: &'static [&'static str],
                system_prompt: &'static str,
                post_history_instructions: &'static str,
                json_data: Option<&'a str>,
            }

            let raw_len = character.json_data.as_deref().map_or(0, str::len);
            // Pre-size output buffer to avoid repeated doubling reallocations on multi-MB cards
            // (typical JSON string escaping expands quotes/backslashes by ~5-12%).
            let estimated_capacity = raw_len
                .saturating_add(raw_len / 8)
                .saturating_add(character.name.len())
                .saturating_add(character.avatar.len())
                .saturating_add(character.chat.len())
                .saturating_add(character.creator.len())
                .saturating_add(character.creator_notes.len())
                .saturating_add(512);
            let mut buf = Vec::with_capacity(estimated_capacity);
            serde_json::to_writer(
                &mut buf,
                &CompactCharacterDtoRef {
                    shallow: character.shallow,
                    name: &character.name,
                    description: "",
                    personality: "",
                    scenario: "",
                    first_mes: "",
                    mes_example: "",
                    avatar: &character.avatar,
                    chat: &character.chat,
                    creator: &character.creator,
                    creator_notes: &character.creator_notes,
                    character_version: &character.character_version,
                    tags: &character.tags,
                    create_date: &create_date,
                    talkativeness: character.talkativeness,
                    fav: character.fav,
                    chat_size: character.chat_size,
                    data_size: character.data_size,
                    date_added: character.date_added,
                    date_last_chat: character.date_last_chat,
                    alternate_greetings: &[],
                    system_prompt: "",
                    post_history_instructions: "",
                    json_data: character.json_data.as_deref(),
                },
            )?;
            // `serde_json::to_writer` always emits valid UTF-8.
            return Ok(String::from_utf8(buf).expect("serde_json emits valid UTF-8"));
        }

        serde_json::to_string(&Self::from(character.clone()))
    }
}

/// Convert from domain model to DTO
impl From<CharacterChat> for CharacterChatDto {
    fn from(chat: CharacterChat) -> Self {
        Self {
            file_name: chat.file_name,
            file_size: chat.file_size,
            chat_items: chat.chat_items,
            last_message: chat.last_message,
            last_message_date: chat.last_message_date,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CharacterDto;
    use chrono::{SecondsFormat, TimeZone, Utc};
    use tt_domain::models::character::Character;

    #[test]
    fn character_dto_falls_back_to_date_added_when_create_date_missing() {
        let character = Character {
            date_added: 1_700_000_000_123,
            ..Default::default()
        };

        let dto = CharacterDto::from(character);
        let expected = Utc
            .timestamp_millis_opt(1_700_000_000_123)
            .single()
            .expect("valid timestamp")
            .to_rfc3339_opts(SecondsFormat::Millis, true);

        assert_eq!(dto.create_date, expected);
    }

    #[test]
    fn v2_character_dto_omits_duplicated_heavy_fields_while_preserving_v1_and_shallow() {
        let raw_book =
            serde_json::value::RawValue::from_string(r#"{"entries":[{"content":"lore"}]}"#.into())
                .unwrap();
        let raw_card = r#"{"spec":"chara_card_v2","data":{"name":"Alice","description":"long","character_book":{"entries":[{"content":"lore"}]}}}"#;

        let mut v2 = Character {
            name: "Alice".to_string(),
            description: "long".to_string(),
            creator: "author".to_string(),
            has_raw_spec: true,
            json_data: Some(raw_card.to_string()),
            ..Default::default()
        };
        v2.data.character_book = Some(raw_book.clone());
        v2.data
            .extensions
            .insert("world", serde_json::json!("WorldA"));

        let v2_from = serde_json::to_value(CharacterDto::from(v2.clone())).unwrap();
        let v2_ref: serde_json::Value =
            serde_json::from_str(&CharacterDto::serialize_from_ref(&v2).unwrap()).unwrap();
        assert_eq!(v2_from, v2_ref);
        assert_eq!(v2_from["creator"], "author");
        assert_eq!(v2_from["json_data"], raw_card);
        assert!(v2_from.get("character_book").is_none());
        assert!(v2_from.get("extensions").is_none());
        assert_eq!(v2_from["description"], "");

        let mut v1 = v2.clone();
        v1.has_raw_spec = false;
        let v1_from = serde_json::to_value(CharacterDto::from(v1)).unwrap();
        assert_eq!(v1_from["description"], "long");
        assert!(v1_from.get("character_book").is_some());
        assert!(v1_from.get("extensions").is_some());
    }
}
