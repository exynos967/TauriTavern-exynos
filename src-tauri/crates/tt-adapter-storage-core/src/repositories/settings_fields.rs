use std::fs;
use std::path::Path;

use serde_json::Value;
use tt_contracts::settings::CORE_FILE;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::settings::{DynamicThemeSettings, TauriTavernSettings};

const NATIVE_FILE: &str = "tauritavern-settings.json";
const DYNAMIC_THEME_FILE: &str = "settings/dynamic-theme.json";

type FieldGroup = (&'static [&'static str], &'static [&'static str]);

// Keep the appearance snapshot aligned with getThemeObject in power-user.js.
const APPEARANCE_FIELDS: &[FieldGroup] = &[
    (&[], &["background"]),
    (
        &["power_user"],
        &[
            "theme",
            "theme_fallback",
            "theme_bindings",
            "blur_strength",
            "main_text_color",
            "italics_text_color",
            "underline_text_color",
            "quote_text_color",
            "blur_tint_color",
            "chat_tint_color",
            "user_mes_blur_tint_color",
            "bot_mes_blur_tint_color",
            "shadow_color",
            "shadow_width",
            "border_color",
            "font_scale",
            "fast_ui_mode",
            "waifuMode",
            "avatar_style",
            "chat_display",
            "toastr_position",
            "noShadows",
            "chat_width",
            "timer_enabled",
            "timestamps_enabled",
            "timestamp_model_icon",
            "mesIDDisplay_enabled",
            "hideChatAvatars_enabled",
            "message_token_count_enabled",
            "message_ttft_enabled",
            "message_token_rate_enabled",
            "message_cache_enabled",
            "expand_message_actions",
            "enableZenSliders",
            "enableLabMode",
            "hotswap_enabled",
            "custom_css",
            "bogus_folders",
            "zoomed_avatar_magnification",
            "reduced_motion",
            "compact_input_area",
            "show_swipe_num_all_messages",
            "click_to_edit",
            "media_display",
        ],
    ),
];

const PRESET_FIELDS: &[FieldGroup] = &[
    (
        &[],
        &[
            "main_api",
            "selected_proxy",
            "amount_gen",
            "max_context",
            "oai_settings",
            "nai_settings",
            "kai_settings",
            "textgenerationwebui_settings",
            "horde_settings",
            "preset_settings",
            "preset_settings_novel",
        ],
    ),
    (
        &["power_user"],
        &["instruct", "context", "sysprompt", "reasoning"],
    ),
    (
        &["extension_settings", "connectionManager"],
        &["selectedProfile", "selectedItem"],
    ),
];

const PERSONA_STATE_FIELDS: &[FieldGroup] = &[
    (&[], &["username", "user_avatar"]),
    (
        &["power_user"],
        &[
            "default_persona",
            "persona_description",
            "persona_description_position",
            "persona_description_depth",
            "persona_description_role",
            "persona_description_lorebook",
            "persona_show_notifications",
            "persona_auto_lock",
            "persona_allow_multi_connections",
        ],
    ),
];

const LAYOUT_FIELDS: &[FieldGroup] = &[
    (
        &[],
        &[
            "firstRun",
            "currentVersion",
            "active_character",
            "active_group",
            "selected_button",
        ],
    ),
    (
        &["power_user"],
        &[
            "movingUI",
            "movingUIState",
            "movingUIPreset",
            "mobile_immersive_fullscreen",
            "charListGrid",
            "sort_field",
            "sort_order",
            "sort_rule",
            "persona_sort_order",
            "show_tag_filters",
            "show_tag_filters_group_candidates",
            "show_tag_filters_group_members",
            "aux_field",
        ],
    ),
    (
        &["accountStorage"],
        &[
            "Characters_PerPage",
            "Personas_PerPage",
            "Personas_GridView",
            "GroupMembers_PerPage",
            "GroupCandidates_PerPage",
            "FeatherlessModels_PerPage",
            "WI_PerPage",
            "WINavLockOn",
            "WINavOpened",
            "LNavLockOn",
            "LNavOpened",
            "NavLockOn",
            "NavOpened",
            "SelectedNavTab",
            "characterSearchFormVisible",
            "world_info_sort_order",
            "DataBank_sortField",
            "DataBank_sortOrder",
        ],
    ),
];

pub(crate) struct UserSettingsSections {
    pub(crate) core: JsonDocument,
    pub(crate) appearance: JsonDocument,
    pub(crate) presets: JsonDocument,
    pub(crate) layout: JsonDocument,
    pub(crate) persona_state: JsonDocument,
}

impl UserSettingsSections {
    pub(crate) fn split(mut settings: JsonDocument) -> serde_json::Result<Self> {
        let mut appearance = JsonDocument::default();
        let mut presets = JsonDocument::default();
        let mut layout = JsonDocument::default();
        let mut persona_state = JsonDocument::default();
        move_fields(&mut settings, &mut appearance, APPEARANCE_FIELDS)?;
        move_fields(&mut settings, &mut presets, PRESET_FIELDS)?;
        move_fields(&mut settings, &mut layout, LAYOUT_FIELDS)?;
        move_fields(&mut settings, &mut persona_state, PERSONA_STATE_FIELDS)?;
        Ok(Self {
            core: settings,
            appearance,
            presets,
            layout,
            persona_state,
        })
    }

    pub(crate) fn into_settings(mut self) -> serde_json::Result<JsonDocument> {
        move_fields(&mut self.appearance, &mut self.core, APPEARANCE_FIELDS)?;
        move_fields(&mut self.presets, &mut self.core, PRESET_FIELDS)?;
        move_fields(&mut self.layout, &mut self.core, LAYOUT_FIELDS)?;
        move_fields(
            &mut self.persona_state,
            &mut self.core,
            PERSONA_STATE_FIELDS,
        )?;
        Ok(self.core)
    }

    pub(crate) fn into_files(self) -> [JsonDocument; 5] {
        [
            self.appearance,
            self.presets,
            self.layout,
            self.persona_state,
            self.core,
        ]
    }

    pub(crate) fn from_files(
        [appearance, presets, layout, persona_state, core]: [JsonDocument; 5],
    ) -> Self {
        Self {
            core,
            appearance,
            presets,
            layout,
            persona_state,
        }
    }
}

fn move_fields(
    source: &mut JsonDocument,
    target: &mut JsonDocument,
    groups: &[FieldGroup],
) -> serde_json::Result<()> {
    for (parents, fields) in groups {
        let Some(source_object) = source.object_mut(parents)? else {
            continue;
        };
        for field in *fields {
            let Some(member) = source_object.remove(field) else {
                continue;
            };
            target.object_entry(parents)?.set(field, member);
        }
    }
    Ok(())
}

/// Validates a staged legacy flat `settings.json` before archive import applies it.
pub fn validate_user_settings_blocking(settings_dir: &Path) -> Result<(), DomainError> {
    let path = settings_dir.join(CORE_FILE);
    let text = match fs::read(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to read {}: {error}",
                path.display()
            )));
        }
    };
    JsonDocument::parse(&text)
        .and_then(UserSettingsSections::split)
        .map(drop)
        .map_err(|error| {
            DomainError::InvalidData(format!("Invalid settings {}: {error}", path.display()))
        })
}

/// Read-only loader for pre-migration legacy flat `default-user/tauritavern-settings.json`
/// before startup migration converts the data directory into SQLite.
pub(crate) fn read_legacy_flat_tauritavern_settings(
    settings_dir: &Path,
    initial_settings: &TauriTavernSettings,
) -> Result<TauriTavernSettings, DomainError> {
    let path = settings_dir.join(NATIVE_FILE);
    let mut defaults = serde_json::to_value(initial_settings)
        .map_err(|e| DomainError::InvalidData(format!("Invalid default settings: {e}")))?;
    defaults
        .as_object_mut()
        .expect("settings object")
        .remove("dynamic_theme");

    let stored = match fs::read_to_string(&path) {
        Ok(text) => Some(serde_json::from_str::<Value>(&text).map_err(|e| {
            DomainError::InvalidData(format!("Invalid settings {}: {e}", path.display()))
        })?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to read {}: {error}",
                path.display()
            )));
        }
    };

    let mut value = stored.unwrap_or(defaults);
    let legacy_theme = value
        .as_object_mut()
        .and_then(|map| map.remove("dynamic_theme"));
    let mut settings = TauriTavernSettings::from_json_value_with_compat(value).map_err(|e| {
        DomainError::InvalidData(format!("Invalid settings {}: {e}", path.display()))
    })?;

    let theme_path = settings_dir.join(DYNAMIC_THEME_FILE);
    settings.dynamic_theme = match fs::read_to_string(&theme_path) {
        Ok(text) => serde_json::from_str::<DynamicThemeSettings>(&text).map_err(|e| {
            DomainError::InvalidData(format!("Invalid {}: {e}", theme_path.display()))
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => match legacy_theme {
            Some(legacy) => serde_json::from_value(legacy).unwrap_or_default(),
            None => DynamicThemeSettings::default(),
        },
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to read {}: {error}",
                theme_path.display()
            )));
        }
    };

    Ok(settings)
}
