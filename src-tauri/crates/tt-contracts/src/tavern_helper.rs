use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::regex_script::{RegexScript, RegexScriptScope};
use tt_domain::models::script::{
    ScriptButton, ScriptExportPolicy, ScriptKey, ScriptRecord, ScriptScopeKind,
    compute_script_sha256, normalize_script_owner,
};
use tt_domain::models::world_info::{
    SelectiveLogic, WorldEntry, WorldEntryCharacterFilter, WorldEntryL1Source, distill,
};

/// Branch-aware variable scope exposed to `window.TavernHelper`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TavernVariableScopeDto {
    Global,
    Preset,
    Character,
    #[default]
    Chat,
    Message,
    Script,
    Extension,
}

fn deserialize_opt_message_id<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    let Some(val) = raw else {
        return Ok(None);
    };
    match val {
        Value::Null => Ok(None),
        Value::Number(num) => num
            .as_i64()
            .map(Some)
            .ok_or_else(|| de::Error::custom(format!("Invalid messageId number: {num}"))),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("latest") {
                return Ok(Some(-1));
            }
            trimmed
                .parse::<i64>()
                .map(Some)
                .map_err(|_| de::Error::custom(format!("Invalid messageId string: `{trimmed}`")))
        }
        other => Err(de::Error::custom(format!(
            "Invalid messageId type: {other}"
        ))),
    }
}

/// Chat context anchor identifying the active conversation and optional floor/swipe.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatContextDto {
    #[serde(default, alias = "chat_ref", skip_serializing_if = "Option::is_none")]
    pub chat_ref: Option<AgentChatRef>,
    #[serde(
        default,
        alias = "stable_chat_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub stable_chat_id: Option<String>,
    #[serde(
        default,
        alias = "character_id",
        alias = "character_avatar",
        skip_serializing_if = "Option::is_none"
    )]
    pub character_id: Option<String>,
    #[serde(
        default,
        alias = "character_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub character_name: Option<String>,
    #[serde(default, alias = "user_name", skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    #[serde(
        default,
        alias = "preset_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub preset_name: Option<String>,
    #[serde(
        default,
        alias = "message_id",
        deserialize_with = "deserialize_opt_message_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub message_id: Option<i64>,
    #[serde(default, alias = "swipe_id", skip_serializing_if = "Option::is_none")]
    pub swipe_id: Option<usize>,
    #[serde(
        default,
        alias = "script_scope_kind",
        skip_serializing_if = "Option::is_none"
    )]
    pub script_scope_kind: Option<ScriptScopeKind>,
    #[serde(
        default,
        alias = "script_owner_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub script_owner_id: Option<String>,
    #[serde(default, alias = "script_id", skip_serializing_if = "Option::is_none")]
    pub script_id: Option<String>,
    #[serde(
        default,
        alias = "extension_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub extension_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernVariableOptionDto {
    #[serde(default, alias = "type")]
    pub scope: TavernVariableScopeDto,
    #[serde(
        default,
        alias = "message_id",
        deserialize_with = "deserialize_opt_message_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub message_id: Option<i64>,
    #[serde(default, alias = "swipe_id", skip_serializing_if = "Option::is_none")]
    pub swipe_id: Option<usize>,
    #[serde(
        default,
        alias = "script_scope_kind",
        skip_serializing_if = "Option::is_none"
    )]
    pub script_scope_kind: Option<ScriptScopeKind>,
    #[serde(
        default,
        alias = "script_owner_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub script_owner_id: Option<String>,
    #[serde(default, alias = "script_id", skip_serializing_if = "Option::is_none")]
    pub script_id: Option<String>,
    #[serde(
        default,
        alias = "extension_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub extension_id: Option<String>,
    /// Optional expected target revision for optimistic CAS updates (rejects with Conflict on mismatch).
    #[serde(
        default,
        alias = "expected_revision",
        skip_serializing_if = "Option::is_none"
    )]
    pub expected_revision: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernVariablesResultDto {
    pub scope: TavernVariableScopeDto,
    #[serde(default)]
    pub scope_key: String,
    #[serde(default)]
    pub revision: u64,
    pub variables: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_occurred: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_message_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_swipe_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_revision_transition:
        Option<tt_domain::models::settings::revision::SettingsRevisionTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_revision: Option<i64>,
}

/// Result of rebinding a chat's bound worldbook via TavernHelper.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatWorldbookRebindResultDto {
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_revision: Option<i64>,
}

/// Result of ensuring/binding a chat worldbook via TavernHelper.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatWorldbookEnsureResultDto {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_revision: Option<i64>,
}

/// Result of atomically rebinding global worldbooks inside SQLite settings storage.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernGlobalWorldbooksRebindResultDto {
    pub names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_revision_transition:
        Option<tt_domain::models::settings::revision::SettingsRevisionTransition>,
}

/// Explicit IPC write DTO for upserting a background script or folder.
/// Intentionally excludes `approved_sha256` and `content_sha256` so IPC callers
/// cannot even attempt to pass execution approval flags during normal writes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernScriptUpsertDto {
    pub id: String,
    pub scope_kind: ScriptScopeKind,
    #[serde(default)]
    pub owner_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub is_folder: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_script_true")]
    pub enabled: bool,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub info: String,
    #[serde(default = "default_script_true")]
    pub button_enabled: bool,
    #[serde(default)]
    pub buttons: Vec<ScriptButton>,
    #[serde(default)]
    pub data: Map<String, Value>,
    #[serde(default)]
    pub export_with: ScriptExportPolicy,
    #[serde(default)]
    pub display_order: i64,
}

fn default_script_true() -> bool {
    true
}

impl TavernScriptUpsertDto {
    pub fn into_record(self, now_ms: i64) -> ScriptRecord {
        let owner_id = normalize_script_owner(self.scope_kind, &self.owner_id);
        let content_sha256 = compute_script_sha256(&self.content);
        ScriptRecord {
            id: self.id.trim().to_string(),
            scope_kind: self.scope_kind,
            owner_id,
            parent_id: self
                .parent_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            is_folder: self.is_folder,
            name: self.name,
            enabled: self.enabled,
            effective_enabled: self.enabled,
            content: self.content,
            content_sha256,
            approved_sha256: None,
            info: self.info,
            button_enabled: self.button_enabled,
            buttons: self.buttons,
            data: self.data,
            export_with: self.export_with,
            display_order: self.display_order,
            updated_at_ms: now_ms,
        }
    }
}

/// Composite script identifier for IPC operations (`delete`, `approve`, `revoke`, `update_buttons`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernScriptKeyDto {
    pub scope: ScriptScopeKind,
    #[serde(default)]
    pub owner_id: String,
    pub id: String,
}

impl TavernScriptKeyDto {
    pub fn into_domain_key(self) -> Result<ScriptKey, tt_domain::errors::DomainError> {
        ScriptKey::new(self.scope, self.owner_id, self.id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernCharLorebooksDto {
    pub primary: Option<String>,
    pub additional: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernLorebookEntryFilterDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uids: Option<Vec<i64>>,
    #[serde(
        default,
        alias = "comment_contains",
        skip_serializing_if = "Option::is_none"
    )]
    pub comment_contains: Option<String>,
    #[serde(
        default,
        alias = "enabled_only",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled_only: Option<bool>,
}

/// Partial or full WorldInfo entry input accepted by `createLorebookEntries` and `setLorebookEntries`.
///
/// Supports both TauriTavern `WorldEntry` camelCase payloads and SillyTavern / community
/// JS-Slash-Runner minimal or `snake_case` card entries (e.g. `{ comment, keys, content }` or
/// `{ uid, content, enabled: false }`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernLorebookEntryInputDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<i64>,
    #[serde(default, alias = "entry_key", skip_serializing_if = "Option::is_none")]
    pub entry_key: Option<String>,
    #[serde(
        default,
        alias = "display_order",
        alias = "order",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_order: Option<i64>,
    #[serde(default, alias = "name", skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, alias = "l1_card", skip_serializing_if = "Option::is_none")]
    pub l1_card: Option<String>,
    #[serde(default, alias = "l1_source", skip_serializing_if = "Option::is_none")]
    pub l1_source: Option<WorldEntryL1Source>,
    #[serde(default, alias = "disable", skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    /// Community TavernHelper inverted toggle (`enabled: true` => `disabled: false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constant: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vectorized: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selective: Option<bool>,
    #[serde(
        default,
        alias = "selective_logic",
        deserialize_with = "deserialize_opt_selective_logic",
        skip_serializing_if = "Option::is_none"
    )]
    pub selective_logic: Option<SelectiveLogic>,
    #[serde(default, alias = "key", skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
    #[serde(
        default,
        alias = "secondary_keys",
        alias = "keysecondary",
        skip_serializing_if = "Option::is_none"
    )]
    pub secondary_keys: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<i32>,
    #[serde(
        default,
        alias = "outlet_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub outlet_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probability: Option<i32>,
    #[serde(
        default,
        alias = "use_probability",
        skip_serializing_if = "Option::is_none"
    )]
    pub use_probability: Option<bool>,
    #[serde(
        default,
        alias = "ignore_budget",
        skip_serializing_if = "Option::is_none"
    )]
    pub ignore_budget: Option<bool>,
    #[serde(default, alias = "scan_depth", skip_serializing_if = "Option::is_none")]
    pub scan_depth: Option<i32>,
    #[serde(
        default,
        alias = "case_sensitive",
        skip_serializing_if = "Option::is_none"
    )]
    pub case_sensitive: Option<bool>,
    #[serde(
        default,
        alias = "match_whole_words",
        skip_serializing_if = "Option::is_none"
    )]
    pub match_whole_words: Option<bool>,
    #[serde(
        default,
        alias = "exclude_recursion",
        skip_serializing_if = "Option::is_none"
    )]
    pub exclude_recursion: Option<bool>,
    #[serde(
        default,
        alias = "prevent_recursion",
        skip_serializing_if = "Option::is_none"
    )]
    pub prevent_recursion: Option<bool>,
    #[serde(
        default,
        alias = "delay_until_recursion",
        skip_serializing_if = "Option::is_none"
    )]
    pub delay_until_recursion: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<i32>,
    #[serde(
        default,
        alias = "inclusion_group",
        alias = "group",
        skip_serializing_if = "Option::is_none"
    )]
    pub inclusion_group: Option<String>,
    #[serde(
        default,
        alias = "group_override",
        skip_serializing_if = "Option::is_none"
    )]
    pub group_override: Option<bool>,
    #[serde(
        default,
        alias = "group_weight",
        skip_serializing_if = "Option::is_none"
    )]
    pub group_weight: Option<i32>,
    #[serde(
        default,
        alias = "use_group_scoring",
        skip_serializing_if = "Option::is_none"
    )]
    pub use_group_scoring: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triggers: Option<Vec<String>>,
    #[serde(
        default,
        alias = "character_filter",
        skip_serializing_if = "Option::is_none"
    )]
    pub character_filter: Option<WorldEntryCharacterFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decorators: Option<Vec<String>>,
    #[serde(
        default,
        alias = "match_sources_mask",
        skip_serializing_if = "Option::is_none"
    )]
    pub match_sources_mask: Option<u32>,
    #[serde(
        default,
        alias = "extra_raw_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub extra_raw_json: Option<String>,
}

impl TavernLorebookEntryInputDto {
    /// Applies every present field onto `target` while preserving unspecified fields and
    /// refreshing derived indexing fields (`content_sha256`, `token_count`, `keys_text`,
    /// `l0_line`, `l1_card`).
    pub fn apply_to(self, target: &mut WorldEntry) {
        let mut content_updated = false;
        let mut explicit_l1_updated = false;

        if let Some(entry_key) = self.entry_key
            && !entry_key.trim().is_empty()
        {
            target.entry_key = entry_key;
        }
        if let Some(display_order) = self.display_order {
            target.display_order = display_order;
        }
        if let Some(comment) = self.comment {
            target.comment = comment;
        }
        if let Some(content) = self.content {
            content_updated = target.content != content;
            target.content = content;
        }
        if let Some(l1_card) = self.l1_card {
            explicit_l1_updated = !l1_card.trim().is_empty();
            target.l1_card = l1_card;
        }
        if let Some(l1_source) = self.l1_source {
            target.l1_source = l1_source;
        } else if explicit_l1_updated {
            target.l1_source = WorldEntryL1Source::Manual;
        }
        if let Some(disabled) = self.disabled {
            target.disabled = disabled;
        } else if let Some(enabled) = self.enabled {
            target.disabled = !enabled;
        }
        if let Some(constant) = self.constant {
            target.constant = constant;
        }
        if let Some(vectorized) = self.vectorized {
            target.vectorized = vectorized;
        }
        if let Some(selective) = self.selective {
            target.selective = selective;
        }
        if let Some(selective_logic) = self.selective_logic {
            target.selective_logic = selective_logic;
        }
        if let Some(keys) = self.keys {
            target.keys = keys;
        }
        if let Some(secondary_keys) = self.secondary_keys {
            target.secondary_keys = secondary_keys;
        }
        if let Some(position) = self.position {
            target.position = position;
        }
        if let Some(depth) = self.depth {
            target.depth = depth;
        }
        if let Some(role) = self.role {
            target.role = role;
        }
        if let Some(outlet_name) = self.outlet_name {
            target.outlet_name = outlet_name;
        }
        if let Some(probability) = self.probability {
            target.probability = probability;
        }
        if let Some(use_probability) = self.use_probability {
            target.use_probability = use_probability;
        }
        if let Some(ignore_budget) = self.ignore_budget {
            target.ignore_budget = ignore_budget;
        }
        if let Some(scan_depth) = self.scan_depth {
            target.scan_depth = Some(scan_depth);
        }
        if let Some(case_sensitive) = self.case_sensitive {
            target.case_sensitive = Some(case_sensitive);
        }
        if let Some(match_whole_words) = self.match_whole_words {
            target.match_whole_words = Some(match_whole_words);
        }
        if let Some(exclude_recursion) = self.exclude_recursion {
            target.exclude_recursion = exclude_recursion;
        }
        if let Some(prevent_recursion) = self.prevent_recursion {
            target.prevent_recursion = prevent_recursion;
        }
        if let Some(delay_until_recursion) = self.delay_until_recursion {
            target.delay_until_recursion = delay_until_recursion;
        }
        if let Some(sticky) = self.sticky {
            target.sticky = Some(sticky);
        }
        if let Some(cooldown) = self.cooldown {
            target.cooldown = Some(cooldown);
        }
        if let Some(delay) = self.delay {
            target.delay = Some(delay);
        }
        if let Some(inclusion_group) = self.inclusion_group {
            target.inclusion_group = inclusion_group;
        }
        if let Some(group_override) = self.group_override {
            target.group_override = group_override;
        }
        if let Some(group_weight) = self.group_weight {
            target.group_weight = group_weight;
        }
        if let Some(use_group_scoring) = self.use_group_scoring {
            target.use_group_scoring = Some(use_group_scoring);
        }
        if let Some(triggers) = self.triggers {
            target.triggers = triggers;
        }
        if let Some(character_filter) = self.character_filter {
            target.character_filter = Some(character_filter);
        }
        if let Some(decorators) = self.decorators {
            target.decorators = decorators;
        }
        if let Some(match_sources_mask) = self.match_sources_mask {
            target.match_sources_mask = match_sources_mask;
        }
        if let Some(extra_raw_json) = self.extra_raw_json
            && extra_raw_json != "{}"
            && !extra_raw_json.trim().is_empty()
        {
            target.extra_raw_json = extra_raw_json;
        }

        let preserve_authored_l1 = explicit_l1_updated
            || (!content_updated && target.l1_source != WorldEntryL1Source::Auto);
        distill::refresh_entry_derived_fields(target, preserve_authored_l1);
    }
}

impl From<WorldEntry> for TavernLorebookEntryInputDto {
    fn from(entry: WorldEntry) -> Self {
        Self {
            uid: Some(entry.uid),
            entry_key: (!entry.entry_key.trim().is_empty()).then_some(entry.entry_key),
            display_order: Some(entry.display_order),
            comment: Some(entry.comment),
            content: Some(entry.content),
            l1_card: (entry.l1_source != WorldEntryL1Source::Auto).then_some(entry.l1_card),
            l1_source: (entry.l1_source != WorldEntryL1Source::Auto).then_some(entry.l1_source),
            disabled: Some(entry.disabled),
            enabled: None,
            constant: Some(entry.constant),
            vectorized: Some(entry.vectorized),
            selective: Some(entry.selective),
            selective_logic: Some(entry.selective_logic),
            keys: Some(entry.keys),
            secondary_keys: Some(entry.secondary_keys),
            position: Some(entry.position),
            depth: Some(entry.depth),
            role: Some(entry.role),
            outlet_name: Some(entry.outlet_name),
            probability: Some(entry.probability),
            use_probability: Some(entry.use_probability),
            ignore_budget: Some(entry.ignore_budget),
            scan_depth: entry.scan_depth,
            case_sensitive: entry.case_sensitive,
            match_whole_words: entry.match_whole_words,
            exclude_recursion: Some(entry.exclude_recursion),
            prevent_recursion: Some(entry.prevent_recursion),
            delay_until_recursion: Some(entry.delay_until_recursion),
            sticky: entry.sticky,
            cooldown: entry.cooldown,
            delay: entry.delay,
            inclusion_group: Some(entry.inclusion_group),
            group_override: Some(entry.group_override),
            group_weight: Some(entry.group_weight),
            use_group_scoring: entry.use_group_scoring,
            triggers: Some(entry.triggers),
            character_filter: entry.character_filter,
            decorators: Some(entry.decorators),
            match_sources_mask: Some(entry.match_sources_mask),
            extra_raw_json: (entry.extra_raw_json != "{}"
                && !entry.extra_raw_json.trim().is_empty())
            .then_some(entry.extra_raw_json),
        }
    }
}

fn deserialize_opt_selective_logic<'de, D>(
    deserializer: D,
) -> Result<Option<SelectiveLogic>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    let Some(val) = raw else {
        return Ok(None);
    };
    match val {
        Value::Number(num) => match num.as_i64() {
            Some(0) => Ok(Some(SelectiveLogic::AndAny)),
            Some(1) => Ok(Some(SelectiveLogic::NotAll)),
            Some(2) => Ok(Some(SelectiveLogic::NotAny)),
            Some(3) => Ok(Some(SelectiveLogic::AndAll)),
            _ => Err(de::Error::custom(format!(
                "Invalid selectiveLogic integer: {num} (expected 0..=3)"
            ))),
        },
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "andany" | "and_any" | "0" => Ok(Some(SelectiveLogic::AndAny)),
            "notall" | "not_all" | "1" => Ok(Some(SelectiveLogic::NotAll)),
            "notany" | "not_any" | "2" => Ok(Some(SelectiveLogic::NotAny)),
            "andall" | "and_all" | "3" => Ok(Some(SelectiveLogic::AndAll)),
            other => Err(de::Error::custom(format!(
                "Invalid selectiveLogic value: `{other}`"
            ))),
        },
        other => Err(de::Error::custom(format!(
            "Invalid selectiveLogic type: {other}"
        ))),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatMessagesOptionsDto {
    #[serde(default, alias = "include_swipes")]
    pub include_swipes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, alias = "hide_state", skip_serializing_if = "Option::is_none")]
    pub hide_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatMessageDto {
    pub message_id: usize,
    pub name: String,
    pub role: String,
    pub is_user: bool,
    pub is_system: bool,
    pub is_hidden: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipe_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatMessagePatchDto {
    #[serde(alias = "message_id")]
    pub message_id: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, alias = "is_hidden", skip_serializing_if = "Option::is_none")]
    pub is_hidden: Option<bool>,
    #[serde(default, alias = "swipe_id", skip_serializing_if = "Option::is_none")]
    pub swipe_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernCreateChatMessageDto {
    #[serde(default = "default_assistant_role")]
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub message: String,
    #[serde(default, alias = "is_hidden")]
    pub is_hidden: bool,
    #[serde(default, alias = "insert_at", skip_serializing_if = "Option::is_none")]
    pub insert_at: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

fn default_assistant_role() -> String {
    "assistant".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernScopedRegexDto {
    pub scope: RegexScriptScope,
    #[serde(flatten)]
    pub script: RegexScript,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernRegexQueryDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<RegexScriptScope>,
    #[serde(
        default,
        alias = "enable_state",
        skip_serializing_if = "Option::is_none"
    )]
    pub enable_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernFormatRegexRequestDto {
    pub text: String,
    pub placement: u8,
    #[serde(default, alias = "is_markdown")]
    pub is_markdown: bool,
    #[serde(default, alias = "is_prompt")]
    pub is_prompt: bool,
    #[serde(default, alias = "is_edit")]
    pub is_edit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernGenerateInjectDto {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub position: String,
    #[serde(default)]
    pub depth: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernGenerateConfigDto {
    #[serde(
        default,
        alias = "generation_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub generation_id: Option<String>,
    #[serde(default, alias = "user_input", skip_serializing_if = "Option::is_none")]
    pub user_input: Option<String>,
    #[serde(default, alias = "should_stream")]
    pub should_stream: bool,
    #[serde(
        default,
        alias = "max_chat_history",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_chat_history: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub injects: Vec<TavernGenerateInjectDto>,
    #[serde(
        default,
        alias = "connection_ref",
        skip_serializing_if = "Option::is_none"
    )]
    pub connection_ref: Option<String>,
    #[serde(default, alias = "model_id", skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(
        default,
        alias = "preset_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub preset_name: Option<String>,
    #[serde(
        default,
        alias = "inline_preset",
        skip_serializing_if = "Option::is_none"
    )]
    pub inline_preset: Option<Value>,
    #[serde(
        default,
        alias = "evaluate_ejs",
        skip_serializing_if = "Option::is_none"
    )]
    pub evaluate_ejs: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernRawPromptMessageDto {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernGenerateRawConfigDto {
    #[serde(
        default,
        alias = "generation_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub generation_id: Option<String>,
    #[serde(default, alias = "user_input", skip_serializing_if = "Option::is_none")]
    pub user_input: Option<String>,
    #[serde(default, alias = "should_stream")]
    pub should_stream: bool,
    #[serde(
        default,
        alias = "ordered_prompts",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub ordered_prompts: Vec<TavernRawPromptMessageDto>,
    #[serde(
        default,
        alias = "connection_ref",
        skip_serializing_if = "Option::is_none"
    )]
    pub connection_ref: Option<String>,
    #[serde(default, alias = "model_id", skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(
        default,
        alias = "preset_name",
        skip_serializing_if = "Option::is_none"
    )]
    pub preset_name: Option<String>,
    #[serde(
        default,
        alias = "inline_preset",
        skip_serializing_if = "Option::is_none"
    )]
    pub inline_preset: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernGenerateResultDto {
    pub generation_id: String,
    pub streaming: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_scopes: Vec<crate::prompt_template::CommittedScopeUpdateDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_revision_transition:
        Option<tt_domain::models::settings::revision::SettingsRevisionTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_revision: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernStopGenerationResultDto {
    pub stopped_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernSlashExecuteResultDto {
    pub pipe: String,
    pub echoes: Vec<String>,
    pub mutated_chat: bool,
    pub mutated_variables: bool,
    pub mutated_world_info: bool,
    pub trigger_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_variables: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_variables: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_scopes: Vec<crate::prompt_template::CommittedScopeUpdateDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_revision_transition:
        Option<tt_domain::models::settings::revision::SettingsRevisionTransition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings_revision_transitions:
        Vec<tt_domain::models::settings::revision::SettingsRevisionTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_revision: Option<i64>,
}

/// Read-only data snapshot backing the thin `window.SillyTavern.getContext()` proxy
/// and the floor/script Local Sync Mirror in sandboxed iframes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernContextSnapshotDto {
    pub chat: Vec<TavernChatMessageDto>,
    pub characters: Vec<Value>,
    pub character_id: Option<usize>,
    pub group_id: Option<String>,
    pub name1: String,
    pub name2: String,
    pub chat_id: Option<String>,
    pub chat_metadata: Value,
    pub variables: Map<String, Value>,
    pub global_variables: Map<String, Value>,
    #[serde(default)]
    pub preset_variables: Map<String, Value>,
    #[serde(default)]
    pub character_variables: Map<String, Value>,
    #[serde(default)]
    pub message_variables: Map<String, Value>,
    #[serde(default)]
    pub latest_message_variables: Map<String, Value>,
    #[serde(default)]
    pub script_variables: Map<String, Value>,
    #[serde(default)]
    pub extension_variables: Map<String, Value>,
    #[serde(default)]
    pub worldbook_names: Vec<String>,
    #[serde(default)]
    pub global_worldbook_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub char_worldbooks: Option<TavernCharLorebooksDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_worldbook_name: Option<String>,
    #[serde(default)]
    pub last_message_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipe_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_swipe_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_storage_id: Option<String>,
    #[serde(default)]
    pub character_regexes_enabled: bool,
    #[serde(default)]
    pub revision: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn variable_option_deserializes_all_scopes_and_latest_message_id() {
        let latest: TavernVariableOptionDto = serde_json::from_value(json!({
            "type": "message",
            "message_id": "latest"
        }))
        .expect("latest message option");
        assert_eq!(latest.scope, TavernVariableScopeDto::Message);
        assert_eq!(latest.message_id, Some(-1));

        // Canonical camelCase script variable option (exact Host JS IPC wire shape, P1-R4-04).
        let canonical_script: TavernVariableOptionDto = serde_json::from_value(json!({
            "scope": "script",
            "scriptScopeKind": "character",
            "scriptOwnerId": "hero",
            "scriptId": "S",
            "expectedRevision": 7
        }))
        .expect("canonical camelCase script option must deserialize cleanly");
        assert_eq!(canonical_script.scope, TavernVariableScopeDto::Script);
        assert_eq!(canonical_script.script_owner_id.as_deref(), Some("hero"));
        assert_eq!(canonical_script.script_id.as_deref(), Some("S"));
        assert_eq!(canonical_script.expected_revision, Some(7));
        let re_encoded =
            serde_json::to_value(&canonical_script).expect("serialize canonical script option");
        assert_eq!(re_encoded["scope"], "script");
        assert_eq!(re_encoded["scriptScopeKind"], "character");
        assert_eq!(re_encoded["scriptOwnerId"], "hero");
        assert_eq!(re_encoded["scriptId"], "S");
        assert_eq!(re_encoded["expectedRevision"], 7);
        let roundtripped: TavernVariableOptionDto =
            serde_json::from_value(re_encoded).expect("roundtrip canonical script option");
        assert_eq!(roundtripped.scope, canonical_script.scope);
        assert_eq!(
            roundtripped.script_scope_kind,
            canonical_script.script_scope_kind
        );
        assert_eq!(
            roundtripped.script_owner_id,
            canonical_script.script_owner_id
        );
        assert_eq!(roundtripped.script_id, canonical_script.script_id);
        assert_eq!(
            roundtripped.expected_revision,
            canonical_script.expected_revision
        );

        // Duplicate camelCase + snake_case fields MUST fail Serde (guards against P1-R4-04).
        let dup_err = serde_json::from_value::<TavernVariableOptionDto>(json!({
            "scope": "script",
            "scriptId": "S",
            "script_id": "S"
        }));
        assert!(dup_err.is_err());

        let neg: TavernVariableOptionDto = serde_json::from_value(json!({
            "type": "message",
            "message_id": -2
        }))
        .expect("negative message option");
        assert_eq!(neg.message_id, Some(-2));

        let script: TavernVariableOptionDto = serde_json::from_value(json!({
            "type": "script",
            "script_id": "mvu-core"
        }))
        .expect("script scope option");
        assert_eq!(script.scope, TavernVariableScopeDto::Script);
        assert_eq!(script.script_id.as_deref(), Some("mvu-core"));

        for (raw, expected) in [
            ("global", TavernVariableScopeDto::Global),
            ("preset", TavernVariableScopeDto::Preset),
            ("character", TavernVariableScopeDto::Character),
            ("chat", TavernVariableScopeDto::Chat),
            ("message", TavernVariableScopeDto::Message),
            ("script", TavernVariableScopeDto::Script),
            ("extension", TavernVariableScopeDto::Extension),
        ] {
            let opt: TavernVariableOptionDto =
                serde_json::from_value(json!({ "type": raw })).expect("scope");
            assert_eq!(opt.scope, expected);
        }
    }
}
