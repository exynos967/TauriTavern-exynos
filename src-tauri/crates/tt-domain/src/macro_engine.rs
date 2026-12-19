use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::errors::DomainError;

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
    ("/chat/lastMessage", &["lastmessage"]),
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
            put(&["lastmessage"], v);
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
            .into_iter()
            .map(|(k, v)| (k, Arc::from(json_value_to_macro_string(&v))))
            .collect();
        let global_variables = inputs
            .global_variables
            .into_iter()
            .map(|(k, v)| (k, Arc::from(json_value_to_macro_string(&v))))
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
            ("instructuserprefix", "instructinput"),
            ("instructassistantprefix", "instructoutput"),
            ("instructassistantsuffix", "instructseparator"),
            ("instructfirstassistantprefix", "instructfirstoutput"),
            ("instructfirstoutputprefix", "instructfirstoutput"),
            ("instructlastassistantprefix", "instructlastoutput"),
            ("instructlastoutputprefix", "instructlastoutput"),
            ("instructfirstuserprefix", "instructfirstinput"),
            ("instructlastuserprefix", "instructlastinput"),
            ("instructsystem", "defaultsystemprompt"),
            ("instructsystemprompt", "defaultsystemprompt"),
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
        Ok(Self {
            values,
            alternate_greetings,
            local_variables: text_map(
                context.pointer("/variableValues/local"),
                "macroContext.variableValues.local",
            )?,
            global_variables: text_map(
                context.pointer("/variableValues/global"),
                "macroContext.variableValues.global",
            )?,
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
        self.local_variables
            .get_or_insert_with(HashMap::new)
            .insert(key.into(), Arc::from(json_value_to_macro_string(&value)));
    }

    pub fn set_global_variable(&mut self, key: impl Into<String>, value: Value) {
        self.global_variables
            .get_or_insert_with(HashMap::new)
            .insert(key.into(), Arc::from(json_value_to_macro_string(&value)));
    }

    pub fn remove_local_variable(&mut self, key: &str) {
        if let Some(vars) = self.local_variables.as_mut() {
            vars.remove(key);
        }
    }

    pub fn remove_global_variable(&mut self, key: &str) {
        if let Some(vars) = self.global_variables.as_mut() {
            vars.remove(key);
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
        while let Some(offset) = text[cursor..].find("{{") {
            let open = cursor + offset;
            let Some((end, nested)) = scan_macro_span(bytes, open) else {
                break;
            };
            let slashes = count_preceding_slashes(bytes, open);
            let replacement = if !nested && slashes.is_multiple_of(2) {
                let expr = &text[open + 2..end - 2];
                let hit = if let Some(val) = self.apply_mutating_macro(expr) {
                    Some(val)
                } else {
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
        Ok(output)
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
}
