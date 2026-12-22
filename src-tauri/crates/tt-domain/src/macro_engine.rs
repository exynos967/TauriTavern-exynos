use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::errors::DomainError;
use crate::models::settings::revision::{get_dot_path_value, parse_variable_path_segments};

pub const MAX_EXPANDED_TEXT_BYTES: usize = 16 * 1024 * 1024;

// Aliases share one captured string. No live frontend state is retained.
const FIELDS: &[(&str, &[&str])] = &[
    ("/names/user", &["user"]),
    ("/names/char", &["char"]),
    ("/names/group", &["group", "charifnotgroup"]),
    ("/names/groupNotMuted", &["groupnotmuted"]),
    ("/names/notChar", &["notchar"]),
    ("/character/charPrompt", &["charprompt"]),
    ("/character/charInstruction", &["charinstruction"]),
    ("/character/charJailbreak", &["charjailbreak"]),
    (
        "/character/description",
        &["description", "chardescription"],
    ),
    (
        "/character/personality",
        &["personality", "charpersonality"],
    ),
    ("/character/scenario", &["scenario", "charscenario"]),
    ("/character/persona", &["persona"]),
    ("/character/personaPosition", &["personaposition"]),
    ("/character/mesExamplesRaw", &["mesexamplesraw"]),
    ("/character/mesExamples", &["mesexamples"]),
    ("/character/charDepthPrompt", &["chardepthprompt"]),
    (
        "/character/creatorNotes",
        &["creatornotes", "charcreatornotes"],
    ),
    (
        "/character/version",
        &["version", "charversion", "char_version"],
    ),
    ("/character/firstMessage", &["greeting", "charfirstmessage"]),
    ("/system/model", &["model"]),
    ("/chat/lastMessage", &["lastmessage", "lastchatmessage"]),
    ("/chat/lastUserMessage", &["lastusermessage"]),
    ("/chat/lastCharMessage", &["lastcharmessage"]),
    ("/chat/lastMessageId", &["lastmessageid"]),
    ("/chat/lastSwipeId", &["lastswipeid"]),
    ("/chat/currentSwipeId", &["currentswipeid"]),
    ("/chat/input", &["input"]),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MacroVariableMutation {
    pub scope: String,
    pub key: String,
    pub previous_value: Option<Value>,
    pub next_value: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct MacroCompileInputs {
    pub user_name: String,
    pub char_name: String,
    pub group_names: Option<String>,
    pub description: Option<String>,
    pub personality: Option<String>,
    pub scenario: Option<String>,
    pub persona: Option<String>,
    pub mes_examples: Option<String>,
    pub system_prompt: Option<String>,
    pub post_history_instructions: Option<String>,
    pub creator_notes: Option<String>,
    pub character_version: Option<String>,
    pub first_message: Option<String>,
    pub alternate_greetings: Vec<String>,
    pub model: Option<String>,
    pub last_message: Option<String>,
    pub last_user_message: Option<String>,
    pub last_char_message: Option<String>,
    pub last_message_id: Option<i64>,
    pub current_swipe_id: Option<i64>,
    pub input: Option<String>,
    pub local_variables: Map<String, Value>,
    pub global_variables: Map<String, Value>,
    pub preset_variables: Map<String, Value>,
    pub character_variables: Map<String, Value>,
    pub message_variables: Map<String, Value>,
    pub outlets: HashMap<String, String>,
    pub seed: u64,
    pub now: Option<DateTime<Utc>>,
}

/// Unified Rust-native SillyTavern macro engine.
///
/// Replaces the read-only `FrozenMacros` subset while remaining strictly deterministic
/// and safe for both read-only snapshot projection (`render`) and stateful compilation
/// (`render_mut`, which records variable mutations for commit or read-only preview diffs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MacroEngine {
    values: HashMap<String, Arc<str>>,
    alternate_greetings: Option<Vec<Arc<str>>>,
    local_variables: Option<HashMap<String, Arc<str>>>,
    global_variables: Option<HashMap<String, Arc<str>>>,
    local_variable_values: Option<Map<String, Value>>,
    global_variable_values: Option<Map<String, Value>>,
    preset_variable_values: Option<Map<String, Value>>,
    character_variable_values: Option<Map<String, Value>>,
    message_variable_values: Option<Map<String, Value>>,
    outlets: Option<HashMap<String, Arc<str>>>,
    seed: u64,
    now_utc: Option<DateTime<Utc>>,
    mutations: Vec<MacroVariableMutation>,
}

impl MacroEngine {
    pub fn from_compile_inputs(inputs: MacroCompileInputs) -> Self {
        let mut values = HashMap::<String, Arc<str>>::new();
        let mut put = |aliases: &[&str], text: &str| {
            let shared: Arc<str> = Arc::from(text);
            for &alias in aliases {
                values.insert(alias.to_string(), shared.clone());
            }
        };

        if !inputs.user_name.is_empty() {
            put(&["user"], &inputs.user_name);
        }
        if !inputs.char_name.is_empty() {
            put(&["char"], &inputs.char_name);
        }
        if let Some(group) = inputs.group_names.as_deref() {
            put(&["group", "charifnotgroup"], group);
        } else if !inputs.char_name.is_empty() {
            put(&["charifnotgroup"], &inputs.char_name);
        }
        if let Some(v) = inputs.description.as_deref() {
            put(&["description", "chardescription"], v);
        }
        if let Some(v) = inputs.personality.as_deref() {
            put(&["personality", "charpersonality"], v);
        }
        if let Some(v) = inputs.scenario.as_deref() {
            put(&["scenario", "charscenario"], v);
        }
        if let Some(v) = inputs.persona.as_deref() {
            put(&["persona"], v);
        }
        if let Some(v) = inputs.mes_examples.as_deref() {
            put(&["mesexamples", "mesexamplesraw"], v);
        }
        if let Some(v) = inputs.system_prompt.as_deref() {
            put(&["charprompt", "system"], v);
        }
        if let Some(v) = inputs.post_history_instructions.as_deref() {
            put(&["charinstruction", "charjailbreak"], v);
        }
        if let Some(v) = inputs.creator_notes.as_deref() {
            put(&["creatornotes", "charcreatornotes"], v);
        }
        if let Some(v) = inputs.character_version.as_deref() {
            put(&["version", "charversion", "char_version"], v);
        }
        if let Some(v) = inputs.first_message.as_deref() {
            put(&["greeting", "charfirstmessage"], v);
        }
        if let Some(v) = inputs.model.as_deref() {
            put(&["model"], v);
        }
        if let Some(v) = inputs.last_message.as_deref() {
            put(&["lastmessage", "lastchatmessage"], v);
        }
        if let Some(v) = inputs.last_user_message.as_deref() {
            put(&["lastusermessage"], v);
        }
        if let Some(v) = inputs.last_char_message.as_deref() {
            put(&["lastcharmessage"], v);
        }
        if let Some(v) = inputs.last_message_id {
            put(&["lastmessageid"], &v.to_string());
        }
        if let Some(v) = inputs.current_swipe_id {
            put(&["currentswipeid"], &v.to_string());
        }
        if let Some(v) = inputs.input.as_deref() {
            put(&["input"], v);
        }

        let local_variables = inputs
            .local_variables
            .iter()
            .map(|(k, v)| (k.clone(), Arc::from(json_value_to_macro_string(v))))
            .collect();
        let global_variables = inputs
            .global_variables
            .iter()
            .map(|(k, v)| (k.clone(), Arc::from(json_value_to_macro_string(v))))
            .collect();
        let outlets = inputs
            .outlets
            .into_iter()
            .map(|(k, v)| (k, Arc::from(v)))
            .collect();

        Self {
            values,
            alternate_greetings: Some(
                inputs
                    .alternate_greetings
                    .into_iter()
                    .map(Arc::from)
                    .collect(),
            ),
            local_variables: Some(local_variables),
            global_variables: Some(global_variables),
            local_variable_values: Some(inputs.local_variables),
            global_variable_values: Some(inputs.global_variables),
            preset_variable_values: Some(inputs.preset_variables),
            character_variable_values: Some(inputs.character_variables),
            message_variable_values: Some(inputs.message_variables),
            outlets: Some(outlets),
            seed: inputs.seed,
            now_utc: inputs.now,
            mutations: Vec::new(),
        }
    }

    pub fn from_context(
        context: &Value,
        extension_prompts: Option<&Value>,
    ) -> Result<Self, DomainError> {
        if !context.is_object() {
            return Err(DomainError::InvalidData(
                "macroContext must be an object".into(),
            ));
        }
        for group in ["names", "character", "system", "chat", "variableValues"] {
            if context.get(group).is_some_and(|value| !value.is_object()) {
                return Err(DomainError::InvalidData(format!(
                    "macroContext.{group} must be an object"
                )));
            }
        }
        let mut values = HashMap::new();
        for &(path, aliases) in FIELDS {
            let Some(value) = context.pointer(path) else {
                continue;
            };
            let text: Arc<str> = match value {
                Value::String(value) => Arc::from(value.as_str()),
                Value::Number(value) => Arc::from(value.to_string()),
                _ => {
                    return Err(DomainError::InvalidData(format!(
                        "macroContext{path} must be a string or number"
                    )));
                }
            };
            for &alias in aliases {
                values.insert(alias.to_string(), text.clone());
            }
        }
        if let Some(builtins) = text_map(context.get("builtins"), "macroContext.builtins")? {
            for (name, value) in builtins {
                values.insert(name.to_ascii_lowercase(), value);
            }
        }
        for (name, fallback) in [
            ("charifnotgroup", "char"),
            ("charinstruction", "charjailbreak"),
            ("charjailbreak", "charinstruction"),
            ("idle_duration", "idleduration"),
            ("maxprompttokens", "maxprompt"),
            ("maxcontexttokens", "maxcontext"),
            ("maxresponsetokens", "maxresponse"),
            ("exampleseparator", "chatseparator"),
        ] {
            if let Some(value) = values.get(fallback).cloned() {
                values.entry(name.to_string()).or_insert(value);
            }
        }
        let alternate_greetings = context
            .pointer("/character/alternateGreetings")
            .map(|value| {
                let items = value.as_array().ok_or_else(|| {
                    DomainError::InvalidData(
                        "macroContext.character.alternateGreetings must be an array".into(),
                    )
                })?;
                items
                    .iter()
                    .map(|value| text_value(value, "macroContext.character.alternateGreetings[]"))
                    .collect::<Result<_, _>>()
            })
            .transpose()?;
        let outlets = extension_prompts
            .map(|value| {
                let prompts = value.as_object().ok_or_else(|| {
                    DomainError::InvalidData("frozen extensionPrompts must be an object".into())
                })?;
                prompts
                    .iter()
                    .filter_map(|(name, prompt)| {
                        name.strip_prefix("customWIOutlet_")
                            .map(|key| (key, prompt))
                    })
                    .map(|(key, prompt)| {
                        text_value(&prompt["value"], &format!("outlet::{key}"))
                            .map(|value| (key.to_string(), value))
                    })
                    .collect::<Result<_, _>>()
            })
            .transpose()?;
        let local_variables = text_map(
            context.pointer("/variableValues/local"),
            "macroContext.variableValues.local",
        )?;
        let global_variables = text_map(
            context.pointer("/variableValues/global"),
            "macroContext.variableValues.global",
        )?;
        let local_variable_values = local_variables.as_ref().map(|map| {
            map.iter()
                .map(|(k, v)| (k.clone(), Value::String(v.to_string())))
                .collect()
        });
        let global_variable_values = global_variables.as_ref().map(|map| {
            map.iter()
                .map(|(k, v)| (k.clone(), Value::String(v.to_string())))
                .collect()
        });
        let preset_variable_values = json_object_map(
            context.pointer("/variableValues/preset"),
            "macroContext.variableValues.preset",
        )?;
        let character_variable_values = json_object_map(
            context.pointer("/variableValues/character"),
            "macroContext.variableValues.character",
        )?;
        let message_variable_values = json_object_map(
            context.pointer("/variableValues/message"),
            "macroContext.variableValues.message",
        )?;
        Ok(Self {
            values,
            alternate_greetings,
            local_variables,
            global_variables,
            local_variable_values,
            global_variable_values,
            preset_variable_values,
            character_variable_values,
            message_variable_values,
            outlets,
            seed: 0,
            now_utc: None,
            mutations: Vec::new(),
        })
    }

    pub fn set_outlet(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.outlets
            .get_or_insert_with(HashMap::new)
            .insert(name.into(), Arc::from(value.into()));
    }

    pub fn set_local_variable(&mut self, key: impl Into<String>, value: Value) {
        let key = key.into();
        self.local_variables
            .get_or_insert_with(HashMap::new)
            .insert(key.clone(), Arc::from(json_value_to_macro_string(&value)));
        self.local_variable_values
            .get_or_insert_with(Map::new)
            .insert(key, value);
    }

    pub fn set_global_variable(&mut self, key: impl Into<String>, value: Value) {
        let key = key.into();
        self.global_variables
            .get_or_insert_with(HashMap::new)
            .insert(key.clone(), Arc::from(json_value_to_macro_string(&value)));
        self.global_variable_values
            .get_or_insert_with(Map::new)
            .insert(key, value);
    }

    pub fn remove_local_variable(&mut self, key: &str) {
        if let Some(vars) = self.local_variables.as_mut() {
            vars.remove(key);
        }
        if let Some(vars) = self.local_variable_values.as_mut() {
            vars.remove(key);
        }
    }

    pub fn remove_global_variable(&mut self, key: &str) {
        if let Some(vars) = self.global_variables.as_mut() {
            vars.remove(key);
        }
        if let Some(vars) = self.global_variable_values.as_mut() {
            vars.remove(key);
        }
    }

    /// Replaces one structured variable scope snapshot in full, keeping string views for
    /// legacy `{{getvar}}` / `{{getglobalvar}}` synchronized with structured TavernHelper macros.
    pub fn replace_scope_variables(&mut self, scope: &str, vars: Map<String, Value>) {
        match scope {
            "global" => {
                self.global_variables = Some(
                    vars.iter()
                        .map(|(k, v)| (k.clone(), Arc::from(json_value_to_macro_string(v))))
                        .collect(),
                );
                self.global_variable_values = Some(vars);
            }
            "preset" => {
                self.preset_variable_values = Some(vars);
            }
            "character" => {
                self.character_variable_values = Some(vars);
            }
            "message" => {
                self.message_variable_values = Some(vars);
            }
            _ => {
                self.local_variables = Some(
                    vars.iter()
                        .map(|(k, v)| (k.clone(), Arc::from(json_value_to_macro_string(v))))
                        .collect(),
                );
                self.local_variable_values = Some(vars);
            }
        }
    }

    pub fn local_variables_as_map(&self) -> Map<String, Value> {
        self.local_variables
            .as_ref()
            .map(|vars| {
                vars.iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn global_variables_as_map(&self) -> Map<String, Value> {
        self.global_variables
            .as_ref()
            .map(|vars| {
                vars.iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn mutations(&self) -> &[MacroVariableMutation] {
        &self.mutations
    }

    /// Exports the captured macro fields into the canonical `macroContext` JSON tree
    /// so `MacroEngine::from_context` can losslessly rehydrate it from a persisted snapshot.
    pub fn to_macro_context_json(&self) -> Value {
        let mut names = Map::new();
        for (key, field) in [
            ("user", "user"),
            ("char", "char"),
            ("group", "group"),
            ("groupNotMuted", "groupnotmuted"),
            ("notChar", "notchar"),
        ] {
            if let Some(val) = self.values.get(field) {
                names.insert(key.to_string(), Value::String(val.to_string()));
            }
        }
        let mut character = Map::new();
        for (key, field) in [
            ("charPrompt", "charprompt"),
            ("charInstruction", "charinstruction"),
            ("description", "description"),
            ("personality", "personality"),
            ("scenario", "scenario"),
            ("persona", "persona"),
            ("mesExamples", "mesexamples"),
            ("creatorNotes", "creatornotes"),
            ("version", "version"),
            ("firstMessage", "greeting"),
        ] {
            if let Some(val) = self.values.get(field) {
                character.insert(key.to_string(), Value::String(val.to_string()));
            }
        }
        let mut system = Map::new();
        if let Some(val) = self.values.get("model") {
            system.insert("model".to_string(), Value::String(val.to_string()));
        }
        let mut chat = Map::new();
        for (key, field) in [
            ("lastMessage", "lastmessage"),
            ("lastChatMessage", "lastchatmessage"),
            ("lastUserMessage", "lastusermessage"),
            ("lastCharMessage", "lastcharmessage"),
            ("lastMessageId", "lastmessageid"),
            ("currentSwipeId", "currentswipeid"),
        ] {
            if let Some(val) = self.values.get(field) {
                chat.insert(key.to_string(), Value::String(val.to_string()));
            }
        }
        serde_json::json!({
            "names": names,
            "character": character,
            "system": system,
            "chat": chat,
        })
    }

    fn lookup_readonly(&self, expression: &str, call_index: usize) -> Option<Cow<'_, str>> {
        let trimmed = expression.trim();
        if trimmed.starts_with("//") {
            return Some(Cow::Borrowed(""));
        }

        // Handle `{{roll:NdM+K}}` single-colon syntax as well as `{{roll::NdM+K}}`.
        if let Some(rest) = trimmed
            .strip_prefix("roll:")
            .or_else(|| trimmed.strip_prefix("ROLL:"))
            && !rest.starts_with(':')
        {
            return eval_roll(rest.trim(), self.seed, call_index).map(Cow::Owned);
        }

        let parts: Vec<&str> = expression.split("::").collect();
        let name = parts[0].trim().to_ascii_lowercase();

        // TavernHelper scoped variable macros (`get_*_variable`, `format_*_variable`,
        // `format_*_variable_quoted`) accept omitted path (`{{format_message_variable}}`),
        // empty path (`{{format_message_variable::}}`), or nested dot/bracket paths
        // (including keys containing literal `::`).
        if let Some(var_value) = self.lookup_tavern_variable_macro(
            &name,
            if parts.len() > 1 {
                Some(parts[1..].join("::"))
            } else {
                None
            },
        ) {
            return Some(var_value);
        }

        if parts.len() == 1 {
            if let Some(captured) = self.values.get(name.as_str()) {
                return Some(Cow::Borrowed(captured.as_ref()));
            }
            return match name.as_str() {
                "space" => Some(Cow::Borrowed(" ")),
                "newline" => Some(Cow::Borrowed("\n")),
                "noop" | "trim" => Some(Cow::Borrowed("")),
                "date" => Some(Cow::Owned(self.format_now("%B %e, %Y").trim().to_string())),
                "time" => Some(Cow::Owned(self.format_now("%H:%M"))),
                "weekday" => Some(Cow::Owned(self.format_now("%A"))),
                "isodate" => Some(Cow::Owned(self.format_now("%Y-%m-%d"))),
                "isotime" => Some(Cow::Owned(self.format_now("%H:%M:%S"))),
                _ => None,
            };
        }

        if parts.len() == 2 {
            let argument = parts[1].trim();
            return match name.as_str() {
                "greeting" | "charfirstmessage" => {
                    let digits = argument.strip_prefix('-').unwrap_or(argument);
                    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                        return None;
                    }
                    if argument.parse::<i64>() == Ok(0) {
                        return self
                            .values
                            .get("greeting")
                            .map(|v| Cow::Borrowed(v.as_ref()));
                    }
                    let greetings = self.alternate_greetings.as_ref()?;
                    Some(Cow::Borrowed(
                        argument
                            .parse::<usize>()
                            .ok()
                            .and_then(|index| index.checked_sub(1))
                            .and_then(|index| greetings.get(index))
                            .map(AsRef::as_ref)
                            .unwrap_or(""),
                    ))
                }
                "getvar" | "getglobalvar" | "outlet" => {
                    let values = match name.as_str() {
                        "getvar" => &self.local_variables,
                        "getglobalvar" => &self.global_variables,
                        _ => &self.outlets,
                    };
                    Some(Cow::Borrowed(
                        values
                            .as_ref()?
                            .get(argument)
                            .map(AsRef::as_ref)
                            .unwrap_or(""),
                    ))
                }
                "hasvar" | "varexists" | "hasglobalvar" | "globalvarexists" => {
                    let values = if matches!(name.as_str(), "hasvar" | "varexists") {
                        &self.local_variables
                    } else {
                        &self.global_variables
                    };
                    Some(Cow::Borrowed(if values.as_ref()?.contains_key(argument) {
                        "true"
                    } else {
                        "false"
                    }))
                }
                "roll" => eval_roll(argument, self.seed, call_index).map(Cow::Owned),
                "random" | "pick" => {
                    let choices: Vec<&str> = argument.split(',').collect();
                    pick_deterministic(&choices, self.seed, expression, call_index)
                        .map(|s| Cow::Owned(s.to_string()))
                }
                _ => None,
            };
        }

        // Multi-argument read-only macros (`{{random::a::b::c}}`, `{{pick::a::b::c}}`).
        match name.as_str() {
            "random" | "pick" => {
                let choices: Vec<&str> = parts[1..].to_vec();
                pick_deterministic(&choices, self.seed, expression, call_index)
                    .map(|s| Cow::Owned(s.to_string()))
            }
            _ => None,
        }
    }

    fn lookup_tavern_variable_macro(
        &self,
        name: &str,
        raw_path: Option<String>,
    ) -> Option<Cow<'_, str>> {
        let (scope_map, format) = match name {
            "get_global_variable" => (&self.global_variable_values, VarMacroFormat::Get),
            "get_preset_variable" => (&self.preset_variable_values, VarMacroFormat::Get),
            "get_character_variable" => (&self.character_variable_values, VarMacroFormat::Get),
            "get_chat_variable" => (&self.local_variable_values, VarMacroFormat::Get),
            "get_message_variable" => (&self.message_variable_values, VarMacroFormat::Get),
            "format_global_variable" => (&self.global_variable_values, VarMacroFormat::Yaml),
            "format_preset_variable" => (&self.preset_variable_values, VarMacroFormat::Yaml),
            "format_character_variable" => (&self.character_variable_values, VarMacroFormat::Yaml),
            "format_chat_variable" => (&self.local_variable_values, VarMacroFormat::Yaml),
            "format_message_variable" => (&self.message_variable_values, VarMacroFormat::Yaml),
            "format_global_variable_quoted" => {
                (&self.global_variable_values, VarMacroFormat::YamlQuoted)
            }
            "format_preset_variable_quoted" => {
                (&self.preset_variable_values, VarMacroFormat::YamlQuoted)
            }
            "format_character_variable_quoted" => {
                (&self.character_variable_values, VarMacroFormat::YamlQuoted)
            }
            "format_chat_variable_quoted" => {
                (&self.local_variable_values, VarMacroFormat::YamlQuoted)
            }
            "format_message_variable_quoted" => {
                (&self.message_variable_values, VarMacroFormat::YamlQuoted)
            }
            _ => return None,
        };
        let vars = scope_map.as_ref()?;
        let path = raw_path.as_deref().unwrap_or("").trim();
        let Some(cleaned) = resolve_scoped_variable_sanitized(vars, path) else {
            return Some(Cow::Borrowed(""));
        };
        let rendered = match format {
            VarMacroFormat::Get => format_macro_get_variable(&cleaned),
            VarMacroFormat::Yaml => format_macro_yaml_variable(&cleaned, false),
            VarMacroFormat::YamlQuoted => format_macro_yaml_variable(&cleaned, true),
        };
        Some(Cow::Owned(rendered))
    }

    fn apply_mutating_macro(&mut self, expression: &str) -> Option<String> {
        let parts: Vec<&str> = expression.split("::").collect();
        let name = parts[0].trim().to_ascii_lowercase();
        match (name.as_str(), parts.len()) {
            ("setvar", 3) => {
                let key = parts[1].trim().to_string();
                let val = parts[2].to_string();
                self.write_var(false, key, val);
                Some(String::new())
            }
            ("setglobalvar", 3) => {
                let key = parts[1].trim().to_string();
                let val = parts[2].to_string();
                self.write_var(true, key, val);
                Some(String::new())
            }
            ("addvar", 3) => {
                let key = parts[1].trim().to_string();
                let delta = parts[2];
                let next = self.add_var(false, key, delta);
                Some(next)
            }
            ("addglobalvar", 3) => {
                let key = parts[1].trim().to_string();
                let delta = parts[2];
                let next = self.add_var(true, key, delta);
                Some(next)
            }
            ("incvar", 2) => {
                let key = parts[1].trim().to_string();
                Some(self.add_var(false, key, "1"))
            }
            ("decvar", 2) => {
                let key = parts[1].trim().to_string();
                Some(self.add_var(false, key, "-1"))
            }
            ("incglobalvar", 2) => {
                let key = parts[1].trim().to_string();
                Some(self.add_var(true, key, "1"))
            }
            ("decglobalvar", 2) => {
                let key = parts[1].trim().to_string();
                Some(self.add_var(true, key, "-1"))
            }
            _ => None,
        }
    }

    fn write_var(&mut self, global: bool, key: String, val: String) {
        let map = if global {
            self.global_variables.get_or_insert_with(HashMap::new)
        } else {
            self.local_variables.get_or_insert_with(HashMap::new)
        };
        let previous = map.insert(key.clone(), Arc::from(val.as_str()));
        let structured_map = if global {
            self.global_variable_values.get_or_insert_with(Map::new)
        } else {
            self.local_variable_values.get_or_insert_with(Map::new)
        };
        structured_map.insert(key.clone(), Value::String(val.clone()));
        self.mutations.push(MacroVariableMutation {
            scope: if global { "global" } else { "local" }.to_string(),
            key,
            previous_value: previous.map(|v| Value::String(v.to_string())),
            next_value: Some(Value::String(val)),
        });
    }

    fn add_var(&mut self, global: bool, key: String, delta: &str) -> String {
        let current = {
            let map = if global {
                self.global_variables.get_or_insert_with(HashMap::new)
            } else {
                self.local_variables.get_or_insert_with(HashMap::new)
            };
            map.get(&key).map(|v| v.to_string()).unwrap_or_default()
        };
        let next = match (current.trim().parse::<f64>(), delta.trim().parse::<f64>()) {
            (Ok(a), Ok(b)) => format_number(a + b),
            (Err(_), Ok(b)) if current.trim().is_empty() => format_number(b),
            _ => format!("{current}{delta}"),
        };
        self.write_var(global, key, next.clone());
        next
    }

    fn format_now(&self, fmt: &str) -> String {
        match self.now_utc {
            Some(dt) => dt.format(fmt).to_string(),
            None => Local::now().format(fmt).to_string(),
        }
    }

    /// Single-pass read-only macro expansion. Inserted values are never rescanned.
    /// Unknown, mutating, and nested expressions stay literal. Backslashes escape an opener.
    pub fn render<'a>(&self, text: &'a str, max_bytes: usize) -> Result<Cow<'a, str>, DomainError> {
        if text.len() > max_bytes {
            return Err(DomainError::InvalidData(format!(
                "macro input exceeds {max_bytes} bytes"
            )));
        }
        let bytes = text.as_bytes();
        let mut cursor = 0;
        let mut copied = 0;
        let mut output: Option<String> = None;
        let mut call_index = 0usize;
        while let Some(offset) = text[cursor..].find("{{") {
            let open = cursor + offset;
            let Some((end, nested)) = scan_macro_span(bytes, open) else {
                break;
            };
            let slashes = count_preceding_slashes(bytes, open);
            let value = if !nested && slashes.is_multiple_of(2) {
                let expr = &text[open + 2..end - 2];
                let hit = self.lookup_readonly(expr, call_index);
                call_index += 1;
                hit
            } else {
                None
            };
            if slashes > 0 || value.is_some() {
                let output = output.get_or_insert_with(String::new);
                append(output, &text[copied..open - slashes], max_bytes)?;
                append(
                    output,
                    &text[open - slashes..open - slashes + slashes / 2],
                    max_bytes,
                )?;
                match value {
                    Some(v) => append(output, &v, max_bytes)?,
                    None => append(output, &text[open..end], max_bytes)?,
                }
                copied = end;
            }
            cursor = end;
        }
        match output {
            Some(mut output) => {
                append(&mut output, &text[copied..], max_bytes)?;
                Ok(Cow::Owned(apply_trim_markers(&output)))
            }
            None => Ok(Cow::Borrowed(text)),
        }
    }

    /// Stateful single-pass macro expansion supporting variable mutations (`setvar`,
    /// `addvar`, `incvar`, `decvar`, and global variants) while recording every change
    /// in `self.mutations()`.
    pub fn render_mut(&mut self, text: &str, max_bytes: usize) -> Result<String, DomainError> {
        self.render_mut_tracked(text, max_bytes)
            .map(|(rendered, _)| rendered)
    }

    /// Like [`Self::render_mut`], additionally returning `accessed_volatile = true` whenever
    /// any mutating macro or volatile read macro (variables, outlets, dice/random, clock/time,
    /// or per-turn chat state) is parsed during expansion.
    pub fn render_mut_tracked(
        &mut self,
        text: &str,
        max_bytes: usize,
    ) -> Result<(String, bool), DomainError> {
        if text.len() > max_bytes {
            return Err(DomainError::InvalidData(format!(
                "macro input exceeds {max_bytes} bytes"
            )));
        }
        let bytes = text.as_bytes();
        let mut cursor = 0;
        let mut copied = 0;
        let mut output = String::with_capacity(text.len());
        let mut call_index = 0usize;
        let mut accessed_volatile = false;
        while let Some(offset) = text[cursor..].find("{{") {
            let open = cursor + offset;
            let Some((end, nested)) = scan_macro_span(bytes, open) else {
                break;
            };
            let slashes = count_preceding_slashes(bytes, open);
            let replacement = if !nested && slashes.is_multiple_of(2) {
                let expr = &text[open + 2..end - 2];
                let hit = if let Some(val) = self.apply_mutating_macro(expr) {
                    accessed_volatile = true;
                    Some(val)
                } else {
                    if is_volatile_readonly_macro(expr) {
                        accessed_volatile = true;
                    }
                    self.lookup_readonly(expr, call_index).map(Cow::into_owned)
                };
                call_index += 1;
                hit
            } else {
                None
            };
            if slashes > 0 || replacement.is_some() {
                append(&mut output, &text[copied..open - slashes], max_bytes)?;
                append(
                    &mut output,
                    &text[open - slashes..open - slashes + slashes / 2],
                    max_bytes,
                )?;
                match replacement {
                    Some(v) => append(&mut output, &v, max_bytes)?,
                    None => append(&mut output, &text[open..end], max_bytes)?,
                }
                copied = end;
            }
            cursor = end;
        }
        append(&mut output, &text[copied..], max_bytes)?;
        Ok((output, accessed_volatile))
    }
}

fn is_tavern_variable_macro_name(name: &str) -> bool {
    matches!(
        name,
        "get_global_variable"
            | "get_preset_variable"
            | "get_character_variable"
            | "get_chat_variable"
            | "get_message_variable"
            | "format_global_variable"
            | "format_preset_variable"
            | "format_character_variable"
            | "format_chat_variable"
            | "format_message_variable"
            | "format_global_variable_quoted"
            | "format_preset_variable_quoted"
            | "format_character_variable_quoted"
            | "format_chat_variable_quoted"
            | "format_message_variable_quoted"
    )
}

fn is_volatile_readonly_macro(expression: &str) -> bool {
    let trimmed = expression.trim();
    if trimmed.is_empty() || trimmed.starts_with("//") {
        return false;
    }

    // Only `{{roll:NdM+K}}` allows a single-colon separator (aligned with `lookup_readonly`).
    if let Some(prefix) = trimmed.get(..5)
        && prefix.eq_ignore_ascii_case("roll:")
        && !trimmed[5..].starts_with(':')
        && !trimmed[5..].trim().is_empty()
    {
        return true;
    }

    let mut parts = expression.split("::");
    let name = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let has_args = parts.next().is_some();

    if is_tavern_variable_macro_name(name.as_str()) {
        return true;
    }

    if has_args {
        matches!(
            name.as_str(),
            "getvar"
                | "getglobalvar"
                | "hasvar"
                | "varexists"
                | "hasglobalvar"
                | "globalvarexists"
                | "outlet"
                | "roll"
                | "random"
                | "pick"
                | "time_utc_offset"
                | "time_diff"
        )
    } else {
        matches!(
            name.as_str(),
            "time"
                | "date"
                | "weekday"
                | "isotime"
                | "isodate"
                | "idle_duration"
                | "idleduration"
                | "lastmessage"
                | "lastchatmessage"
                | "lastusermessage"
                | "lastcharmessage"
                | "lastmessageid"
                | "lastswipeid"
                | "currentswipeid"
                | "input"
                | "groupnotmuted"
                | "chat_index"
        )
    }
}

fn scan_macro_span(bytes: &[u8], open: usize) -> Option<(usize, bool)> {
    let mut end = open + 2;
    let mut depth = 1usize;
    let mut nested = false;
    while end + 1 < bytes.len() && depth > 0 {
        match &bytes[end..end + 2] {
            b"{{" => {
                depth += 1;
                nested = true;
                end += 2;
            }
            b"}}" => {
                depth -= 1;
                end += 2;
            }
            _ => end += 1,
        }
    }
    if depth == 0 {
        Some((end, nested))
    } else {
        None
    }
}

fn count_preceding_slashes(bytes: &[u8], open: usize) -> usize {
    bytes[..open]
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'\\')
        .count()
}

fn apply_trim_markers(text: &str) -> String {
    text.to_string()
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.is_finite() && value.abs() < 9_007_199_254_740_992.0 {
        format!("{}", value as i64)
    } else {
        value.to_string()
    }
}

fn json_value_to_macro_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn deterministic_u64(seed: u64, label: &str, call_index: usize) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(seed.to_le_bytes());
    hasher.update((call_index as u64).to_le_bytes());
    hasher.update(label.as_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 has >= 8 bytes"))
}

fn pick_deterministic<'a>(
    choices: &[&'a str],
    seed: u64,
    label: &str,
    call_index: usize,
) -> Option<&'a str> {
    if choices.is_empty() {
        return None;
    }
    let idx = (deterministic_u64(seed, label, call_index) as usize) % choices.len();
    Some(choices[idx])
}

/// Evaluates standard dice notation (`d20`, `2d6`, `3d8+4`, `1d100-5`) deterministically.
fn eval_roll(spec: &str, seed: u64, call_index: usize) -> Option<String> {
    let clean: String = spec.chars().filter(|c| !c.is_whitespace()).collect();
    let lower = clean.to_ascii_lowercase();
    let (dice_part, modifier) = if let Some((lhs, rhs)) = lower.split_once('+') {
        (lhs, rhs.parse::<i64>().ok()?)
    } else if let Some((lhs, rhs)) = lower.split_once('-') {
        (lhs, -rhs.parse::<i64>().ok()?)
    } else {
        (lower.as_str(), 0i64)
    };
    let (count_str, sides_str) = dice_part.split_once('d')?;
    let count: usize = if count_str.is_empty() {
        1
    } else {
        count_str.parse().ok()?
    };
    let sides: u64 = sides_str.parse().ok()?;
    if count == 0 || count > 1_000 || sides == 0 || sides > 1_000_000 {
        return None;
    }
    let mut total = modifier;
    for i in 0..count {
        let roll = (deterministic_u64(seed, spec, call_index.wrapping_mul(1024) + i) % sides) + 1;
        total += roll as i64;
    }
    Some(total.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VarMacroFormat {
    Get,
    Yaml,
    YamlQuoted,
}

/// Recursively strips all object keys beginning with `$` (such as MVU `$meta` / `$internal`).
pub fn strip_dollar_metadata_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if k.starts_with('$') {
                    continue;
                }
                out.insert(k.clone(), strip_dollar_metadata_keys(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(strip_dollar_metadata_keys).collect()),
        primitive => primitive.clone(),
    }
}

fn resolve_scoped_variable_sanitized(root: &Map<String, Value>, path: &str) -> Option<Value> {
    if path.is_empty() || path == "." {
        return Some(strip_dollar_metadata_keys(&Value::Object(root.clone())));
    }
    if path.starts_with('$') {
        return None;
    }
    if let Some(exact) = root.get(path) {
        return Some(strip_dollar_metadata_keys(exact));
    }
    let segments = parse_variable_path_segments(path);
    if segments.is_empty() || segments.iter().any(|seg| seg.starts_with('$')) {
        return None;
    }
    get_dot_path_value(root, path).map(strip_dollar_metadata_keys)
}

fn format_macro_get_variable(value: &Value) -> String {
    match value {
        // Matches JS-Slash-Runner >= 3.3.1: bare string values are NOT wrapped in extra quotes.
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn format_macro_yaml_variable(value: &Value, quote_strings: bool) -> String {
    if quote_strings {
        let mut out = String::new();
        emit_quoted_yaml(value, 0, &mut out);
        out.trim_end().to_string()
    } else {
        yaml_serde::to_string(value)
            .map(|s| s.trim_end().to_string())
            .unwrap_or_default()
    }
}

fn is_plain_yaml_key(key: &str) -> bool {
    if key.is_empty()
        || key.trim() != key
        || matches!(
            key.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off"
        )
        || key.parse::<f64>().is_ok()
    {
        return false;
    }
    let first = key.chars().next().unwrap_or(' ');
    if matches!(
        first,
        '-' | '?'
            | ':'
            | ','
            | '['
            | ']'
            | '{'
            | '}'
            | '#'
            | '&'
            | '*'
            | '!'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '@'
            | '`'
    ) {
        return false;
    }
    !key.chars().any(|c| c.is_control())
        && !key.contains(": ")
        && !key.contains(" #")
        && !key.ends_with(':')
}

fn format_yaml_key(key: &str) -> String {
    if is_plain_yaml_key(key) {
        key.to_string()
    } else {
        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
    }
}

fn emit_quoted_yaml_inline(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("null".to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))),
        Value::Array(arr) if arr.is_empty() => Some("[]".to_string()),
        Value::Object(map) if map.is_empty() => Some("{}".to_string()),
        _ => None,
    }
}

fn emit_quoted_yaml(value: &Value, indent: usize, out: &mut String) {
    if let Some(inline) = emit_quoted_yaml_inline(value) {
        out.push_str(&inline);
        return;
    }
    let pad = " ".repeat(indent);
    match value {
        Value::Object(map) => {
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                    out.push_str(&pad);
                }
                let formatted_key = format_yaml_key(k);
                if let Some(inline) = emit_quoted_yaml_inline(v) {
                    out.push_str(&formatted_key);
                    out.push_str(": ");
                    out.push_str(&inline);
                } else {
                    out.push_str(&formatted_key);
                    out.push_str(":\n");
                    out.push_str(&" ".repeat(indent + 2));
                    emit_quoted_yaml(v, indent + 2, out);
                }
            }
        }
        Value::Array(arr) => {
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                    out.push_str(&pad);
                }
                out.push_str("- ");
                if let Some(inline) = emit_quoted_yaml_inline(item) {
                    out.push_str(&inline);
                } else {
                    emit_quoted_yaml(item, indent + 2, out);
                }
            }
        }
        _ => {}
    }
}

fn json_object_map(
    value: Option<&Value>,
    path: &str,
) -> Result<Option<Map<String, Value>>, DomainError> {
    value
        .map(|value| {
            value
                .as_object()
                .cloned()
                .ok_or_else(|| DomainError::InvalidData(format!("{path} must be an object")))
        })
        .transpose()
}

fn text_value(value: &Value, path: &str) -> Result<Arc<str>, DomainError> {
    value
        .as_str()
        .map(Arc::from)
        .ok_or_else(|| DomainError::InvalidData(format!("{path} must be a string")))
}

fn text_map(
    value: Option<&Value>,
    path: &str,
) -> Result<Option<HashMap<String, Arc<str>>>, DomainError> {
    value
        .map(|value| {
            let values = value
                .as_object()
                .ok_or_else(|| DomainError::InvalidData(format!("{path} must be an object")))?;
            values
                .iter()
                .map(|(key, value)| {
                    text_value(value, &format!("{path}.{key}")).map(|value| (key.clone(), value))
                })
                .collect()
        })
        .transpose()
}

fn append(output: &mut String, text: &str, max_bytes: usize) -> Result<(), DomainError> {
    if text.len() > max_bytes.saturating_sub(output.len()) {
        return Err(DomainError::InvalidData(format!(
            "macro expansion exceeds {max_bytes} bytes"
        )));
    }
    output.push_str(text);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replays_values_once_with_aliases_and_literal_expressions() {
        let macros = MacroEngine::from_context(
            &json!({
                "names": { "char": "小明" },
                "character": { "description": "{{char}}\n第二行", "personaPosition": 0 }
            }),
            None,
        )
        .unwrap();
        assert_eq!(
            macros
                .render("{{CHAR}}: {{charDescription}} / {{personaPosition}}", 100)
                .unwrap(),
            "小明: {{char}}\n第二行 / 0"
        );
        for text in [
            "{{unknown}}",
            "{{setvar::x::1}}",
            "{{getvar::{{char}}}}",
            "{{char",
        ] {
            assert_eq!(macros.render(text, 100).unwrap(), text);
        }
        assert_eq!(
            macros.render(r"\{{char}} \\{{char}}", 100).unwrap(),
            r"{{char}} \小明"
        );
        assert!(macros.render("{{description}}", 17).is_err());
    }

    #[test]
    fn reads_literal_arguments_and_executes_mutating_macros_and_deterministic_rolls() {
        let mut engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            char_name: "Alice".into(),
            user_name: "Bob".into(),
            seed: 42,
            ..Default::default()
        });
        let out = engine
            .render_mut(
                "{{setvar::hp::10}}{{incvar::hp}}/{{getvar::hp}}/{{roll:2d6+3}}/{{random::a::b::c}}",
                256,
            )
            .unwrap();
        assert!(out.starts_with("11/11/"));
        assert_eq!(engine.mutations().len(), 2);
        assert_eq!(
            engine.local_variables_as_map().get("hp"),
            Some(&json!("11"))
        );

        // Deterministic roll repeatability with identical seed.
        let again = MacroEngine::from_compile_inputs(MacroCompileInputs {
            seed: 42,
            ..Default::default()
        });
        assert_eq!(
            again.render("{{roll:2d6+3}}", 64).unwrap(),
            again.render("{{roll:2d6+3}}", 64).unwrap()
        );
    }

    #[test]
    fn expands_all_tavern_helper_variable_macros_with_dollar_stripping_and_yaml() {
        let engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            global_variables: serde_json::from_value(json!({
                "神乐光": { "好感度": 50, "$meta": { "secret": true } }
            }))
            .unwrap(),
            preset_variables: serde_json::from_value(json!({
                "mode": "story",
                "difficulty": "100/100"
            }))
            .unwrap(),
            character_variables: serde_json::from_value(json!({
                "title": "Knight",
                "$internal": "hidden"
            }))
            .unwrap(),
            local_variables: serde_json::from_value(json!({
                "商品": [{ "内容": "剑" }, { "内容": "药水" }]
            }))
            .unwrap(),
            message_variables: serde_json::from_value(json!({
                "stat_data": {
                    "$meta": { "extensible": true },
                    "络络": {
                        "$meta": { "strictTemplate": true },
                        "熟络度": [42, "朋友"],
                        "体力值": "100/100"
                    },
                    "世界": { "时间阶段": "早上" }
                }
            }))
            .unwrap(),
            ..Default::default()
        });

        // Unquoted bare string scalar (`get_*_variable` >= JS-Slash-Runner 3.3.1)
        assert_eq!(
            engine
                .render("{{get_message_variable::stat_data.世界.时间阶段}}", 1024)
                .unwrap(),
            "早上"
        );
        // Dot & bracket array indexing across scopes
        assert_eq!(
            engine
                .render(
                    "{{get_global_variable::神乐光.好感度}}|{{get_preset_variable::mode}}|{{get_character_variable::title}}|{{get_chat_variable::商品.1.内容}}|{{get_message_variable::stat_data.络络.熟络度[0]}}",
                    1024
                )
                .unwrap(),
            "50|story|Knight|药水|42"
        );
        // Recursive `$` key stripping on JSON output
        let get_obj = engine
            .render("{{get_message_variable::stat_data.络络}}", 1024)
            .unwrap();
        assert!(!get_obj.contains("$meta"));
        assert!(get_obj.contains("\"体力值\":\"100/100\""));
        // Direct `$` path query is hidden (returns empty)
        assert_eq!(
            engine
                .render("{{get_message_variable::stat_data.$meta}}", 1024)
                .unwrap(),
            ""
        );
        // Missing variable path expands to empty string rather than leaking macro syntax
        assert_eq!(
            engine
                .render("{{format_message_variable::nonexistent.path}}", 1024)
                .unwrap(),
            ""
        );
        // YAML formatting strips `$` keys and trims trailing newline
        let formatted_yaml = engine
            .render("{{format_message_variable::stat_data.络络}}", 1024)
            .unwrap();
        assert!(!formatted_yaml.contains("$meta"));
        assert!(!formatted_yaml.ends_with('\n'));
        assert!(formatted_yaml.contains("体力值: 100/100"));
        assert!(formatted_yaml.contains("- 42"));
        assert!(formatted_yaml.contains("- 朋友"));

        // Quoted YAML formatting double-quotes all string values (JS-Slash-Runner 4.11.3)
        let formatted_quoted = engine
            .render("{{format_message_variable_quoted::stat_data.络络}}", 1024)
            .unwrap();
        assert!(!formatted_quoted.contains("$meta"));
        assert!(formatted_quoted.contains("体力值: \"100/100\""));
        assert!(formatted_quoted.contains("- 42"));
        assert!(formatted_quoted.contains("- \"朋友\""));

        // All five scopes support format_* and format_*_quoted (including omitted path)
        let all_char = engine
            .render("{{format_character_variable_quoted}}", 1024)
            .unwrap();
        assert_eq!(all_char, "title: \"Knight\"");
        let preset_quoted = engine
            .render("{{format_preset_variable_quoted::difficulty}}", 1024)
            .unwrap();
        assert_eq!(preset_quoted, "\"100/100\"");
    }

    #[test]
    fn render_mut_tracked_distinguishes_static_and_volatile_macros() {
        let mut outlets = HashMap::new();
        outlets.insert("foo".to_string(), "bar".to_string());
        let mut engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            char_name: "Alice".into(),
            user_name: "Bob".into(),
            description: Some("A calm explorer.".into()),
            last_message: Some("Hello there".into()),
            local_variables: serde_json::from_value(json!({ "hp": 10 })).unwrap(),
            outlets,
            seed: 7,
            now: DateTime::from_timestamp(1_700_000_000, 0),
            ..Default::default()
        });

        let (static_out, static_volatile) = engine
            .render_mut_tracked(
                "{{char}} / {{user}} / {{description}} / {{// time}} / \\{{getvar::hp}}",
                256,
            )
            .unwrap();
        assert_eq!(
            static_out,
            "Alice / Bob / A calm explorer. /  / {{getvar::hp}}"
        );
        assert!(!static_volatile);

        for static_literal in [
            "{{time: noon}}",
            "{{input: sword}}",
            "{{format_message_variable_custom}}",
        ] {
            let (rendered, volatile) = engine.render_mut_tracked(static_literal, 256).unwrap();
            assert_eq!(rendered, static_literal);
            assert!(!volatile, "expected volatile=false for {static_literal}");
        }

        for expr in [
            "{{getvar::hp}}",
            "{{setvar::x::1}}",
            "{{roll:1d6}}",
            "{{roll:2d6}}",
            "{{lastMessage}}",
            "{{time}}",
            "{{outlet::foo}}",
            "{{format_message_variable_quoted::stat_data}}",
            "{{get_global_variable::world}}",
            "{{time_UTC_offset::+8}}",
            "{{input}}",
            "{{groupNotMuted}}",
            "{{chat_index}}",
        ] {
            let (_, volatile) = engine.render_mut_tracked(expr, 256).unwrap();
            assert!(volatile, "expected volatile=true for {expr}");
        }

        // Unset volatile macro still marks accessed_volatile so caches do not freeze turn-0 gaps.
        let mut empty = MacroEngine::default();
        let (rendered, volatile) = empty.render_mut_tracked("{{lastMessage}}", 256).unwrap();
        assert_eq!(rendered, "{{lastMessage}}");
        assert!(volatile);
    }
}
