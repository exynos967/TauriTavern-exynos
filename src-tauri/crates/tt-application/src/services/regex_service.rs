use std::sync::Arc;

use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::preset::PresetType;
use tt_domain::models::regex_script::{
    JsRegexFallback, RegexExecutionOptions, RegexScript, RegexScriptScope,
    apply_regex_scripts_with_fallback,
};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;

use crate::errors::ApplicationError;

/// Key in `native_settings` storing native Global regex scripts.
pub const TAVERN_REGEX_GLOBAL_NATIVE_KEY: &str = "tavern_regex_global";

#[derive(Debug, Clone, Default)]
pub struct RegexQuery {
    pub scope: Option<RegexScriptScope>,
    pub enable_state: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScopedRegex {
    pub scope: RegexScriptScope,
    pub script: RegexScript,
}

/// Native 3-layer Regex service (Global -> Preset -> Character Scoped) backed by Rust repositories.
pub struct RegexService {
    settings_repository: Arc<dyn SettingsRepository>,
    character_repository: Arc<dyn CharacterRepository>,
    preset_repository: Arc<dyn PresetRepository>,
    js_regex_fallback: Option<Arc<dyn JsRegexFallback>>,
}

impl RegexService {
    pub fn new(
        settings_repository: Arc<dyn SettingsRepository>,
        character_repository: Arc<dyn CharacterRepository>,
        preset_repository: Arc<dyn PresetRepository>,
    ) -> Self {
        Self {
            settings_repository,
            character_repository,
            preset_repository,
            js_regex_fallback: None,
        }
    }

    pub fn with_js_regex_fallback(mut self, js_regex_fallback: Arc<dyn JsRegexFallback>) -> Self {
        self.js_regex_fallback = Some(js_regex_fallback);
        self
    }

    pub fn js_regex_fallback(&self) -> Option<&dyn JsRegexFallback> {
        self.js_regex_fallback.as_deref()
    }

    /// Checks SillyTavern's authoritative `extension_settings.character_allowed_regex` allowlist
    /// for a canonical character storage stem (matching both `<stem>.png` and `<stem>`).
    pub async fn is_character_regexes_enabled(
        &self,
        character_stem: &str,
    ) -> Result<bool, ApplicationError> {
        let stem = character_stem
            .trim()
            .strip_suffix(".png")
            .or_else(|| character_stem.trim().strip_suffix(".PNG"))
            .unwrap_or(character_stem.trim());
        if stem.is_empty() {
            return Ok(false);
        }
        let stored = match self.settings_repository.load_shared_user_settings().await {
            Ok(stored) => stored,
            Err(tt_domain::errors::DomainError::NotFound(_)) => return Ok(false),
            Err(err) => return Err(ApplicationError::from(err)),
        };
        let allowed = stored
            .settings
            .get::<Vec<String>>(&["extension_settings", "character_allowed_regex"])
            .ok()
            .flatten()
            .unwrap_or_default();
        let expected_png = format!("{stem}.png");
        Ok(allowed
            .iter()
            .any(|entry| entry == &expected_png || entry == stem))
    }

    pub async fn get_global_regexes(&self) -> Result<Vec<RegexScript>, ApplicationError> {
        if let Some(raw) = self
            .settings_repository
            .load_native_json(TAVERN_REGEX_GLOBAL_NATIVE_KEY)
            .await?
        {
            return serde_json::from_str::<Vec<RegexScript>>(&raw).map_err(|err| {
                ApplicationError::InternalError(format!(
                    "Invalid stored global regex scripts: {err}"
                ))
            });
        }
        // Fallback read from existing ST user settings (`extension_settings.regex`) before first native save.
        let stored = match self.settings_repository.load_shared_user_settings().await {
            Ok(stored) => stored,
            Err(tt_domain::errors::DomainError::NotFound(_)) => return Ok(Vec::new()),
            Err(err) => return Err(ApplicationError::from(err)),
        };
        let scripts = stored
            .settings
            .get::<Vec<RegexScript>>(&["extension_settings", "regex"])
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "Invalid legacy user settings `extension_settings.regex`: {err}"
                ))
            })?
            .unwrap_or_default();
        Ok(scripts)
    }

    pub async fn get_preset_regexes(
        &self,
        preset_name: &str,
    ) -> Result<Vec<RegexScript>, ApplicationError> {
        let name = preset_name.trim();
        if name.is_empty() {
            return Ok(Vec::new());
        }
        let doc = match self
            .preset_repository
            .get_preset(name, &PresetType::OpenAI)
            .await?
        {
            Some(doc) => doc,
            None => match self
                .preset_repository
                .get_default_preset(name, &PresetType::OpenAI)
                .await?
            {
                Some(doc) => doc,
                None => return Ok(Vec::new()),
            },
        };
        let scripts = doc
            .get::<Vec<RegexScript>>(&["extensions", "regex_scripts"])
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "Invalid preset regex_scripts in `{name}`: {err}"
                ))
            })?
            .unwrap_or_default();
        Ok(scripts)
    }

    pub async fn get_character_regexes(
        &self,
        character_name: &str,
    ) -> Result<Vec<RegexScript>, ApplicationError> {
        let name = character_name.trim();
        if name.is_empty() {
            return Ok(Vec::new());
        }
        let Some(character) = crate::services::prompt_template_service::load_optional_character(
            self.character_repository.as_ref(),
            name,
        )
        .await?
        else {
            return Ok(Vec::new());
        };
        let Some(raw_scripts) = character.data.extensions.get("regex_scripts") else {
            return Ok(Vec::new());
        };
        if raw_scripts.is_null() {
            return Ok(Vec::new());
        }
        serde_json::from_value::<Vec<RegexScript>>(raw_scripts.clone()).map_err(|err| {
            ApplicationError::ValidationError(format!(
                "Invalid character regex_scripts on `{name}`: {err}"
            ))
        })
    }

    /// Loads effective regex scripts across Global -> Preset -> Character Scoped in exact ST order.
    pub async fn list_effective_regexes(
        &self,
        character_name: Option<&str>,
        preset_name: Option<&str>,
        query: &RegexQuery,
    ) -> Result<Vec<ScopedRegex>, ApplicationError> {
        let mut out = Vec::new();
        let wants = |scope: RegexScriptScope| query.scope.is_none() || query.scope == Some(scope);

        if wants(RegexScriptScope::Global) {
            for script in self.get_global_regexes().await? {
                out.push(ScopedRegex {
                    scope: RegexScriptScope::Global,
                    script,
                });
            }
        }
        if wants(RegexScriptScope::Preset)
            && let Some(preset) = preset_name.filter(|s| !s.trim().is_empty())
        {
            for script in self.get_preset_regexes(preset).await? {
                out.push(ScopedRegex {
                    scope: RegexScriptScope::Preset,
                    script,
                });
            }
        }
        if wants(RegexScriptScope::Scoped)
            && let Some(ch) = character_name.filter(|s| !s.trim().is_empty())
        {
            for script in self.get_character_regexes(ch).await? {
                out.push(ScopedRegex {
                    scope: RegexScriptScope::Scoped,
                    script,
                });
            }
        }

        if let Some(enable_state) = query.enable_state.as_deref() {
            match enable_state.to_ascii_lowercase().as_str() {
                "enabled" => out.retain(|item| !item.script.disabled),
                "disabled" => out.retain(|item| item.script.disabled),
                _ => {}
            }
        }

        Ok(out)
    }

    /// Fast synchronous entry using this service's configured JS regex fallback (if any).
    pub fn apply_scripts(
        &self,
        scripts: &[RegexScript],
        text: &str,
        options: RegexExecutionOptions,
        macros: Option<&MacroEngine>,
    ) -> Result<String, ApplicationError> {
        Self::apply_preloaded_scripts_with_fallback(
            scripts,
            text,
            options,
            macros,
            self.js_regex_fallback.as_deref(),
        )
    }

    /// Fast synchronous entry for `ContextCompilerService` using scripts loaded once per compile.
    pub fn apply_preloaded_scripts(
        scripts: &[RegexScript],
        text: &str,
        options: RegexExecutionOptions,
        macros: Option<&MacroEngine>,
    ) -> Result<String, ApplicationError> {
        Self::apply_preloaded_scripts_with_fallback(scripts, text, options, macros, None)
    }

    /// Applies preloaded scripts with an optional ECMAScript regex fallback engine.
    pub fn apply_preloaded_scripts_with_fallback(
        scripts: &[RegexScript],
        text: &str,
        options: RegexExecutionOptions,
        macros: Option<&MacroEngine>,
        js_fallback: Option<&dyn JsRegexFallback>,
    ) -> Result<String, ApplicationError> {
        if scripts.is_empty() || text.is_empty() {
            return Ok(text.to_string());
        }
        apply_regex_scripts_with_fallback(scripts, text, options, macros, js_fallback)
            .map_err(ApplicationError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use tt_contracts::byte_commit::CommitBegin;
    use tt_domain::errors::DomainError;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::character::Character;
    use tt_domain::models::persona::Personas;
    use tt_domain::models::settings::revision::{SettingsRevisionTransition, UserSettingsRevision};
    use tt_domain::models::settings::{ChatBackupSettings, SettingsSnapshot, TauriTavernSettings};
    use tt_ports::avatar_images::ImageCrop;
    use tt_ports::repositories::character_repository::{CharacterChat, CharacterCreateResult};
    use tt_ports::repositories::settings_repository::{
        PresetsSettingsSnapshot, SettingsAggregateSignature, SettingsCommitResult,
        StoredUserSettings,
    };

    enum SettingsLoadMode {
        Doc(JsonDocument),
        NotFound,
        IoError(String),
    }

    struct StubSettingsRepo {
        user_settings: StdMutex<SettingsLoadMode>,
        native_json: StdMutex<HashMap<String, String>>,
    }

    impl StubSettingsRepo {
        fn with_doc(doc: JsonDocument) -> Self {
            Self {
                user_settings: StdMutex::new(SettingsLoadMode::Doc(doc)),
                native_json: StdMutex::new(HashMap::new()),
            }
        }

        fn with_mode(mode: SettingsLoadMode) -> Self {
            Self {
                user_settings: StdMutex::new(mode),
                native_json: StdMutex::new(HashMap::new()),
            }
        }

        fn set_native(&self, key: &str, value: Option<String>) {
            let mut map = self.native_json.lock().unwrap();
            match value {
                Some(raw) => {
                    map.insert(key.to_string(), raw);
                }
                None => {
                    map.remove(key);
                }
            }
        }
    }

    #[async_trait]
    impl SettingsRepository for StubSettingsRepo {
        async fn save_tauritavern_settings(
            &self,
            _: &TauriTavernSettings,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
            unimplemented!()
        }
        async fn reset_tauritavern_settings(
            &self,
            _: ChatBackupSettings,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn save_user_settings(&self, _: JsonDocument) -> Result<Personas, DomainError> {
            unimplemented!()
        }
        async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
            match &*self.user_settings.lock().unwrap() {
                SettingsLoadMode::Doc(doc) => Ok(StoredUserSettings {
                    settings: doc.clone(),
                    revision: UserSettingsRevision {
                        hash_algorithm: String::new(),
                        settings_hash: String::new(),
                    },
                    section_hashes: BTreeMap::new(),
                }),
                SettingsLoadMode::NotFound => {
                    Err(DomainError::NotFound("settings missing".to_string()))
                }
                SettingsLoadMode::IoError(msg) => Err(DomainError::file_io(
                    "read",
                    "settings.json",
                    std::io::Error::other(msg.clone()),
                )),
            }
        }
        async fn reset_user_settings(&self, _: &[String]) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn begin_commit(
            &self,
            _: Option<UserSettingsRevision>,
        ) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish_commit(
            &self,
            _: &str,
            _: u64,
        ) -> Result<SettingsCommitResult, DomainError> {
            unimplemented!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn create_snapshot(&self, _: JsonDocument) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError> {
            unimplemented!()
        }
        async fn load_snapshot(&self, _: &str) -> Result<JsonDocument, DomainError> {
            unimplemented!()
        }
        async fn get_sillytavern_settings_signature(
            &self,
        ) -> Result<SettingsAggregateSignature, DomainError> {
            unimplemented!()
        }
        async fn get_themes(&self) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_moving_ui_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_quick_reply_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_reasoning_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            unimplemented!()
        }
        async fn get_presets_snapshot(&self) -> Result<PresetsSettingsSnapshot, DomainError> {
            unimplemented!()
        }
        async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn load_native_json(&self, key: &str) -> Result<Option<String>, DomainError> {
            Ok(self.native_json.lock().unwrap().get(key).cloned())
        }
        async fn update_global_worldbooks(
            &self,
            _: Vec<String>,
        ) -> Result<(Vec<String>, SettingsRevisionTransition), DomainError> {
            unimplemented!()
        }
    }

    #[derive(Default)]
    struct StubCharacterRepo {
        characters: HashMap<String, Character>,
    }

    #[async_trait]
    impl CharacterRepository for StubCharacterRepo {
        async fn find_by_name(
            &self,
            name: &str,
        ) -> Result<tt_ports::repositories::character_repository::StoredCharacter, DomainError>
        {
            self.characters
                .get(name)
                .cloned()
                .map(
                    |character| tt_ports::repositories::character_repository::StoredCharacter {
                        character,
                        card_json: String::new(),
                    },
                )
                .ok_or_else(|| DomainError::NotFound(format!("character not found: {name}")))
        }
        async fn find_all(&self) -> Result<Vec<Character>, DomainError> {
            Ok(self.characters.values().cloned().collect())
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            Ok(self.characters.values().map(|c| c.avatar.clone()).collect())
        }
        async fn delete(&self, _: &str, _: bool) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn write_character_card_json(
            &self,
            _: &str,
            _: &str,
            _: Option<&Path>,
            _: Option<ImageCrop>,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rename(&self, _: &str, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn duplicate(&self, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn import_character(
            &self,
            _: &Path,
            _: Option<String>,
        ) -> Result<tt_ports::repositories::character_repository::StoredCharacter, DomainError>
        {
            unimplemented!()
        }
        async fn replace_character(
            &self,
            _: &Path,
            _: &str,
            _: &str,
        ) -> Result<tt_ports::repositories::character_repository::StoredCharacter, DomainError>
        {
            unimplemented!()
        }
        async fn read_character_card_json(&self, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn export_character_png_bytes(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
        async fn create_with_avatar(
            &self,
            _: &str,
            _: &str,
            _: Option<&Path>,
            _: Option<ImageCrop>,
        ) -> Result<CharacterCreateResult, DomainError> {
            unimplemented!()
        }
        async fn get_character_chats(
            &self,
            _: &str,
            _: bool,
        ) -> Result<Vec<CharacterChat>, DomainError> {
            unimplemented!()
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    #[derive(Default)]
    struct StubPresetRepo {
        user_presets: HashMap<String, JsonDocument>,
        default_presets: HashMap<String, JsonDocument>,
    }

    #[async_trait]
    impl PresetRepository for StubPresetRepo {
        async fn save_preset(
            &self,
            _: &str,
            _: &PresetType,
            _: JsonDocument,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_preset(&self, _: &str, _: &PresetType) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn preset_exists(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<bool, DomainError> {
            Ok(*preset_type == PresetType::OpenAI && self.user_presets.contains_key(name))
        }
        async fn get_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, DomainError> {
            if *preset_type == PresetType::OpenAI {
                return Ok(self.user_presets.get(name).cloned());
            }
            Ok(None)
        }
        async fn get_default_preset(
            &self,
            name: &str,
            preset_type: &PresetType,
        ) -> Result<Option<JsonDocument>, DomainError> {
            if *preset_type == PresetType::OpenAI {
                return Ok(self.default_presets.get(name).cloned());
            }
            Ok(None)
        }
    }

    fn make_script(id: &str, disabled: bool) -> RegexScript {
        RegexScript {
            id: id.to_string(),
            script_name: id.to_string(),
            find_regex: "foo".to_string(),
            replace_string: "bar".to_string(),
            trim_strings: Vec::new(),
            placement: vec![2],
            disabled,
            markdown_only: false,
            prompt_only: false,
            run_on_edit: false,
            substitute_regex: 0,
            min_depth: None,
            max_depth: None,
            extra: serde_json::Map::new(),
        }
    }

    #[tokio::test]
    async fn is_character_regexes_enabled_matches_extensions_handles_blank_missing_and_propagates_io()
     {
        // Include `""` and `".png"` in the whitelist to ensure blank stems still return `Ok(false)`.
        let doc = JsonDocument::parse(
            br#"{"extension_settings":{"character_allowed_regex":["Alice.png","Bob","",".png"]}}"#,
        )
        .unwrap();
        let service = RegexService::new(
            Arc::new(StubSettingsRepo::with_doc(doc)),
            Arc::new(StubCharacterRepo::default()),
            Arc::new(StubPresetRepo::default()),
        );

        for allowed in [
            "Alice",
            "Alice.png",
            " Alice.PNG ",
            "Bob",
            "Bob.png",
            "Bob.PNG",
        ] {
            assert!(
                service
                    .is_character_regexes_enabled(allowed)
                    .await
                    .expect("check allowed"),
                "expected `{allowed}` to match whitelist"
            );
        }
        assert!(
            !service
                .is_character_regexes_enabled("Charlie.png")
                .await
                .expect("check disallowed")
        );
        for blank in ["", "   ", ".png", ".PNG", " .png "] {
            assert!(
                !service
                    .is_character_regexes_enabled(blank)
                    .await
                    .expect("blank stem returns false"),
                "expected `{blank}` to return false even when present in whitelist"
            );
        }

        // Missing settings file maps to Ok(false).
        let missing_service = RegexService::new(
            Arc::new(StubSettingsRepo::with_mode(SettingsLoadMode::NotFound)),
            Arc::new(StubCharacterRepo::default()),
            Arc::new(StubPresetRepo::default()),
        );
        assert!(
            !missing_service
                .is_character_regexes_enabled("Alice.png")
                .await
                .expect("missing settings returns false")
        );

        // Storage I/O errors must propagate rather than silently returning false.
        let io_error_service = RegexService::new(
            Arc::new(StubSettingsRepo::with_mode(SettingsLoadMode::IoError(
                "disk read failure".to_string(),
            ))),
            Arc::new(StubCharacterRepo::default()),
            Arc::new(StubPresetRepo::default()),
        );
        let err = io_error_service
            .is_character_regexes_enabled("Alice.png")
            .await
            .expect_err("underlying I/O error must propagate");
        assert!(matches!(err, ApplicationError::InternalError(_)));
        assert!(err.to_string().contains("disk read failure"));
    }

    #[tokio::test]
    async fn is_character_regexes_enabled_short_circuits_blank_stems_before_loading_settings() {
        let io_error_service = RegexService::new(
            Arc::new(StubSettingsRepo::with_mode(SettingsLoadMode::IoError(
                "disk read failure".to_string(),
            ))),
            Arc::new(StubCharacterRepo::default()),
            Arc::new(StubPresetRepo::default()),
        );

        for blank in ["", "   ", ".png", ".PNG", " .PNG "] {
            assert!(
                !io_error_service
                    .is_character_regexes_enabled(blank)
                    .await
                    .expect("blank stem must short-circuit before loading settings"),
                "expected `{blank}` to short-circuit to false"
            );
        }
    }

    #[tokio::test]
    async fn list_effective_regexes_preserves_order_prefers_native_over_legacy_and_filters() {
        let legacy_global = vec![make_script("legacy-global", false)];
        let native_global = vec![
            make_script("native-global-on", false),
            make_script("native-global-off", true),
        ];
        let preset_scripts = vec![
            make_script("preset-on", false),
            make_script("preset-off", true),
        ];
        let scoped_scripts = vec![
            make_script("scoped-on", false),
            make_script("scoped-off", true),
        ];

        let user_settings_doc = JsonDocument::from_serialize(&serde_json::json!({
            "extension_settings": {
                "regex": legacy_global,
            }
        }))
        .unwrap();
        let settings_repo = Arc::new(StubSettingsRepo::with_doc(user_settings_doc));
        settings_repo.set_native(
            TAVERN_REGEX_GLOBAL_NATIVE_KEY,
            Some(serde_json::to_string(&native_global).unwrap()),
        );

        let mut presets = StubPresetRepo::default();
        presets.default_presets.insert(
            "DefaultPreset".to_string(),
            JsonDocument::from_serialize(&serde_json::json!({
                "extensions": {
                    "regex_scripts": preset_scripts,
                }
            }))
            .unwrap(),
        );

        let mut alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            ..Default::default()
        };
        alice.data.extensions.insert(
            "regex_scripts",
            serde_json::to_value(&scoped_scripts).unwrap(),
        );
        let mut chars = StubCharacterRepo::default();
        chars.characters.insert("Alice".to_string(), alice);

        let service = RegexService::new(settings_repo.clone(), Arc::new(chars), Arc::new(presets));

        // 1. Native settings take precedence over legacy `extension_settings.regex`, and order is Global -> Preset -> Scoped.
        let all = service
            .list_effective_regexes(Some("Alice"), Some("DefaultPreset"), &RegexQuery::default())
            .await
            .expect("list all effective regexes");
        let ids_and_scopes: Vec<(RegexScriptScope, &str)> = all
            .iter()
            .map(|item| (item.scope, item.script.id.as_str()))
            .collect();
        assert_eq!(
            ids_and_scopes,
            vec![
                (RegexScriptScope::Global, "native-global-on"),
                (RegexScriptScope::Global, "native-global-off"),
                (RegexScriptScope::Preset, "preset-on"),
                (RegexScriptScope::Preset, "preset-off"),
                (RegexScriptScope::Scoped, "scoped-on"),
                (RegexScriptScope::Scoped, "scoped-off"),
            ]
        );

        // 2. Scope filtering isolates a single layer.
        let preset_only = service
            .list_effective_regexes(
                Some("Alice"),
                Some("DefaultPreset"),
                &RegexQuery {
                    scope: Some(RegexScriptScope::Preset),
                    enable_state: None,
                },
            )
            .await
            .expect("filter preset scope");
        assert_eq!(
            preset_only
                .iter()
                .map(|item| item.script.id.as_str())
                .collect::<Vec<_>>(),
            vec!["preset-on", "preset-off"]
        );

        // 3. enable_state filtering ("enabled" vs "disabled", case-insensitive).
        let enabled_only = service
            .list_effective_regexes(
                Some("Alice"),
                Some("DefaultPreset"),
                &RegexQuery {
                    scope: None,
                    enable_state: Some("ENABLED".to_string()),
                },
            )
            .await
            .expect("filter enabled");
        assert_eq!(
            enabled_only
                .iter()
                .map(|item| item.script.id.as_str())
                .collect::<Vec<_>>(),
            vec!["native-global-on", "preset-on", "scoped-on"]
        );

        let disabled_scoped = service
            .list_effective_regexes(
                Some("Alice"),
                Some("DefaultPreset"),
                &RegexQuery {
                    scope: Some(RegexScriptScope::Scoped),
                    enable_state: Some("disabled".to_string()),
                },
            )
            .await
            .expect("filter disabled scoped");
        assert_eq!(
            disabled_scoped
                .iter()
                .map(|item| item.script.id.as_str())
                .collect::<Vec<_>>(),
            vec!["scoped-off"]
        );

        // 4. Removing native setting falls back to legacy `extension_settings.regex`.
        settings_repo.set_native(TAVERN_REGEX_GLOBAL_NATIVE_KEY, None);
        let fallback = service
            .list_effective_regexes(
                None,
                None,
                &RegexQuery {
                    scope: Some(RegexScriptScope::Global),
                    enable_state: None,
                },
            )
            .await
            .expect("legacy fallback");
        assert_eq!(
            fallback
                .iter()
                .map(|item| item.script.id.as_str())
                .collect::<Vec<_>>(),
            vec!["legacy-global"]
        );
    }
}
