use std::collections::{BTreeMap, HashSet};

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, de};

pub const EXTENSION_PROMPT_NONE: i32 = -1;
pub const EXTENSION_PROMPT_IN_PROMPT: i32 = 0;
pub const EXTENSION_PROMPT_IN_CHAT: i32 = 1;
pub const EXTENSION_PROMPT_BEFORE_PROMPT: i32 = 2;

pub const EXTENSION_ROLE_SYSTEM: u8 = 0;
pub const EXTENSION_ROLE_USER: u8 = 1;
pub const EXTENSION_ROLE_ASSISTANT: u8 = 2;

pub const NAMES_BEHAVIOR_NONE: i32 = 0;
pub const NAMES_BEHAVIOR_FORCE: i32 = 1;
pub const NAMES_BEHAVIOR_ALWAYS: i32 = 2;

pub const DEFAULT_STORY_STRING: &str = "{{#if system}}{{system}}\n{{/if}}{{#if description}}{{description}}\n{{/if}}{{#if personality}}{{char}}'s personality: {{personality}}\n{{/if}}{{#if scenario}}Scenario: {{scenario}}\n{{/if}}{{#if persona}}{{persona}}\n{{/if}}";
pub const DEFAULT_EXAMPLE_SEPARATOR: &str = "***";
pub const DEFAULT_CHAT_START: &str = "***";
pub const DEFAULT_TOKEN_PADDING: usize = 64;

const MAX_HANDLEBARS_DEPTH: usize = 64;
const CONTINUE_FORMAT_TOKEN: &str = "\u{0000}\u{fffc}\u{0000}\u{fffd}";

/// SillyTavern Story String & Text Completion context configuration (`power_user.context` + related flags).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoryStringConfig {
    pub story_string: String,
    pub example_separator: String,
    pub chat_start: String,
    /// `0 = IN_PROMPT`, `1 = IN_CHAT`, `2 = BEFORE_PROMPT`
    pub story_string_position: i32,
    pub story_string_depth: usize,
    /// `0 = SYSTEM`, `1 = USER`, `2 = ASSISTANT`
    pub story_string_role: u8,
    pub use_stop_strings: bool,
    pub names_as_stop_strings: bool,
    pub always_force_name2: bool,
    pub trim_sentences: bool,
    pub single_line: bool,
    pub collapse_newlines: bool,
    pub pin_examples: bool,
    pub strip_examples: bool,
}

impl Default for StoryStringConfig {
    fn default() -> Self {
        Self {
            story_string: DEFAULT_STORY_STRING.to_string(),
            example_separator: DEFAULT_EXAMPLE_SEPARATOR.to_string(),
            chat_start: DEFAULT_CHAT_START.to_string(),
            story_string_position: EXTENSION_PROMPT_IN_PROMPT,
            story_string_depth: 1,
            story_string_role: EXTENSION_ROLE_SYSTEM,
            use_stop_strings: true,
            names_as_stop_strings: true,
            always_force_name2: false,
            trim_sentences: false,
            single_line: false,
            collapse_newlines: false,
            pin_examples: false,
            strip_examples: false,
        }
    }
}

fn deserialize_names_behavior<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Number(num) => {
            let n = num
                .as_i64()
                .ok_or_else(|| de::Error::custom("Invalid names_behavior integer"))?;
            Ok(match n {
                n if n <= 0 => NAMES_BEHAVIOR_NONE,
                1 => NAMES_BEHAVIOR_FORCE,
                _ => NAMES_BEHAVIOR_ALWAYS,
            })
        }
        serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "none" | "0" | "-1" => Ok(NAMES_BEHAVIOR_NONE),
            "force" | "1" => Ok(NAMES_BEHAVIOR_FORCE),
            "always" | "2" => Ok(NAMES_BEHAVIOR_ALWAYS),
            other => Err(de::Error::custom(format!(
                "Invalid names_behavior value: `{other}`"
            ))),
        },
        serde_json::Value::Null => Ok(NAMES_BEHAVIOR_FORCE),
        other => Err(de::Error::custom(format!(
            "Invalid names_behavior type: {other}"
        ))),
    }
}

/// SillyTavern Instruct Mode configuration (`power_user.instruct`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstructModeConfig {
    pub enabled: bool,
    pub input_sequence: String,
    pub input_suffix: String,
    pub output_sequence: String,
    #[serde(alias = "separator_sequence")]
    pub output_suffix: String,
    pub system_sequence: String,
    pub system_suffix: String,
    pub stop_sequence: String,
    pub first_input_sequence: String,
    pub first_output_sequence: String,
    pub last_input_sequence: String,
    pub last_output_sequence: String,
    pub last_system_sequence: String,
    pub story_string_prefix: String,
    pub story_string_suffix: String,
    pub user_alignment_message: String,
    pub wrap: bool,
    #[serde(alias = "macro")]
    pub macro_replace: bool,
    /// `0 = NONE ("none")`, `1 = FORCE ("force")`, `2 = ALWAYS ("always")`
    #[serde(deserialize_with = "deserialize_names_behavior")]
    pub names_behavior: i32,
    pub names_force_groups: bool,
    pub system_same_as_user: bool,
    pub sequences_as_stop_strings: bool,
    pub skip_examples: bool,
}

impl Default for InstructModeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            input_sequence: "### Instruction:".to_string(),
            input_suffix: String::new(),
            output_sequence: "### Response:".to_string(),
            output_suffix: String::new(),
            system_sequence: String::new(),
            system_suffix: String::new(),
            stop_sequence: String::new(),
            first_input_sequence: String::new(),
            first_output_sequence: String::new(),
            last_input_sequence: String::new(),
            last_output_sequence: String::new(),
            last_system_sequence: String::new(),
            story_string_prefix: String::new(),
            story_string_suffix: String::new(),
            user_alignment_message: String::new(),
            wrap: true,
            macro_replace: true,
            names_behavior: NAMES_BEHAVIOR_FORCE,
            names_force_groups: false,
            system_same_as_user: false,
            sequences_as_stop_strings: true,
            skip_examples: false,
        }
    }
}

impl InstructModeConfig {
    /// Resolves effective `names_behavior`, honoring legacy `names_force_groups: true`.
    pub fn effective_names_behavior(&self) -> i32 {
        if self.names_behavior == NAMES_BEHAVIOR_ALWAYS {
            NAMES_BEHAVIOR_ALWAYS
        } else if self.names_behavior == NAMES_BEHAVIOR_FORCE || self.names_force_groups {
            NAMES_BEHAVIOR_FORCE
        } else {
            NAMES_BEHAVIOR_NONE
        }
    }
}

/// SillyTavern System Prompt configuration (`power_user.sysprompt` + preference flags).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SysPromptConfig {
    pub enabled: bool,
    pub content: String,
    pub post_history: String,
    pub prefer_character_prompt: bool,
    pub prefer_character_jailbreak: bool,
}

impl Default for SysPromptConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            content:
                "Write {{char}}'s next reply in a fictional chat between {{char}} and {{user}}."
                    .to_string(),
            post_history: String::new(),
            prefer_character_prompt: true,
            prefer_character_jailbreak: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextCompletionRole {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextCompletionMessage {
    pub role: TextCompletionRole,
    pub name: String,
    pub text: String,
    pub is_user: bool,
    pub is_system: bool,
    pub is_example: bool,
    pub force_avatar: bool,
    pub original_index: Option<usize>,
}

impl Default for TextCompletionMessage {
    fn default() -> Self {
        Self {
            role: TextCompletionRole::User,
            name: String::new(),
            text: String::new(),
            is_user: false,
            is_system: false,
            is_example: false,
            force_avatar: false,
            original_index: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextCompletionExtensionPrompt {
    pub identifier: String,
    pub value: String,
    pub position: i32,
    pub depth: usize,
    pub role: u8,
    pub scan: bool,
}

impl Default for TextCompletionExtensionPrompt {
    fn default() -> Self {
        Self {
            identifier: String::new(),
            value: String::new(),
            position: EXTENSION_PROMPT_IN_PROMPT,
            depth: 0,
            role: EXTENSION_ROLE_SYSTEM,
            scan: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CfgCombineMode {
    #[default]
    Replace,
    Combine,
}

/// CFG Guidance Scale positive/negative prompt configuration (`src/scripts/cfg-scale.js`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CfgPromptConfig {
    pub guidance_scale: f64,
    pub positive_prompt: Option<String>,
    pub negative_prompt: Option<String>,
    /// Injection depth from the end of `mesSend` (`0` = append inline to last message, `>= 1` = insert before depth).
    pub insertion_depth: usize,
    /// Separator used when combining multi-scope CFG prompts (default `"\n"`).
    pub separator: String,
    pub combine_mode: CfgCombineMode,
}

impl Default for CfgPromptConfig {
    fn default() -> Self {
        Self {
            guidance_scale: 1.0,
            positive_prompt: None,
            negative_prompt: None,
            insertion_depth: 1,
            separator: "\n".to_string(),
            combine_mode: CfgCombineMode::Replace,
        }
    }
}

impl CfgPromptConfig {
    /// CFG is active iff `guidance_scale` is finite and not equal to `1.0`.
    pub fn is_active(&self) -> bool {
        self.guidance_scale.is_finite() && (self.guidance_scale - 1.0).abs() > f64::EPSILON
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextCompletionGenerationType {
    #[default]
    Normal,
    Regenerate,
    Swipe,
    Continue,
    Impersonate,
    Quiet,
}

impl TextCompletionGenerationType {
    pub fn parse_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "regenerate" => Self::Regenerate,
            "swipe" => Self::Swipe,
            "continue" => Self::Continue,
            "impersonate" => Self::Impersonate,
            "quiet" => Self::Quiet,
            _ => Self::Normal,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructSequenceOverride {
    None,
    First,
    Last,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoryStringParams<'a> {
    pub system: &'a str,
    pub wi_before: &'a str,
    pub wi_after: &'a str,
    pub description: &'a str,
    pub personality: &'a str,
    pub scenario: &'a str,
    pub persona: &'a str,
    pub char_name: &'a str,
    pub user_name: &'a str,
    pub anchor_before: &'a str,
    pub anchor_after: &'a str,
    pub mes_examples: &'a str,
    pub mes_examples_raw: &'a str,
}

impl<'a> StoryStringParams<'a> {
    fn lookup_known(&self, key: &str) -> Option<&'a str> {
        match key {
            "system" => Some(self.system),
            "wiBefore" | "loreBefore" => Some(self.wi_before),
            "wiAfter" | "loreAfter" => Some(self.wi_after),
            "description" => Some(self.description),
            "personality" => Some(self.personality),
            "scenario" => Some(self.scenario),
            "persona" => Some(self.persona),
            "char" => Some(self.char_name),
            "user" => Some(self.user_name),
            "anchorBefore" => Some(self.anchor_before),
            "anchorAfter" => Some(self.anchor_after),
            "mesExamples" => Some(self.mes_examples),
            "mesExamplesRaw" => Some(self.mes_examples_raw),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AssembleTextCompletionInput {
    pub story_config: StoryStringConfig,
    pub instruct: InstructModeConfig,
    pub sysprompt: SysPromptConfig,
    pub cfg: Option<CfgPromptConfig>,
    pub user_name: String,
    pub char_name: String,
    pub is_group: bool,
    pub group_member_names: Vec<String>,
    pub generation_type: TextCompletionGenerationType,
    pub max_context: usize,
    pub max_response: usize,
    pub token_padding: usize,
    pub system_prompt: String,
    pub jailbreak: String,
    pub description: String,
    pub personality: String,
    pub scenario: String,
    pub persona: String,
    pub world_info_before: String,
    pub world_info_after: String,
    pub world_info_examples_before: Vec<String>,
    pub world_info_examples_after: Vec<String>,
    pub character_mes_examples: String,
    pub history: Vec<TextCompletionMessage>,
    /// Set to true if the caller already removed the swiped tail message (e.g. via `up_to_message_count`).
    pub swipe_already_trimmed: bool,
    pub extension_prompts: Vec<TextCompletionExtensionPrompt>,
    pub quiet_prompt: Option<String>,
    pub quiet_to_loud: bool,
    pub quiet_name: Option<String>,
    pub prompt_bias: String,
    pub is_user_prompt_bias: bool,
    pub force_name2: bool,
    pub custom_stopping_strings: Vec<String>,
    pub custom_stopping_strings_macro: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextCompletionProvenanceSegment {
    pub segment: TextCompletionSegmentKind,
    pub identifier: String,
    pub label: String,
    pub tokens: usize,
    pub cache_pinned: bool,
    pub message_index: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextCompletionSegmentKind {
    StaticStoryString,
    StaticExamples,
    HistoryChat,
    HistoryInjection,
    EphemeralTail,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssembledTextCompletionPrompt {
    pub prompt: String,
    pub stop_strings: Vec<String>,
    pub positive_prompt: Option<String>,
    pub negative_prompt: Option<String>,
    pub cfg_guidance_scale: Option<f64>,
    pub prompt_tokens: usize,
    pub max_prompt_tokens: usize,
    pub cfg_overhead_tokens: usize,
    pub story_string: String,
    pub story_string_tokens: usize,
    pub examples_tokens: usize,
    pub history_tokens: usize,
    pub ephemeral_tail_tokens: usize,
    pub history_message_count: usize,
    pub included_examples_count: usize,
    pub segments: Vec<TextCompletionProvenanceSegment>,
}

/// Replaces case-insensitive `{{name}}` placeholder in Instruct Mode sequences.
pub fn replace_name_macro(text: &str, name: &str) -> String {
    if !text.contains("{{") {
        return text.to_string();
    }
    let re = Regex::new(r"(?i)\{\{name\}\}").expect("static regex");
    re.replace_all(text, name).into_owned()
}

/// Collapses consecutive newlines (`\n+`) into a single `\n` (matches `power_user.collapse_newlines`).
pub fn collapse_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_newline = false;
    for ch in text.chars() {
        if ch == '\n' {
            if !prev_newline {
                out.push('\n');
                prev_newline = true;
            }
        } else {
            prev_newline = false;
            out.push(ch);
        }
    }
    out
}

/// Removes `{{trim}}` and all immediately adjacent `\r?\n` newlines (matches ST `MacroEngine` post-processing).
pub fn apply_trim_macro(text: &str) -> String {
    if !text.contains("{{") {
        return text.to_string();
    }
    let re = Regex::new(r"(?i)(?:\r?\n)*\{\{trim\}\}(?:\r?\n)*").expect("static regex");
    re.replace_all(text, "").into_owned()
}

/// Renders SillyTavern's Story String Handlebars template subset (`{{#if}}`/`{{else}}`/`{{/if}}`,
/// `{{#unless}}`/`{{else}}`/`{{/unless}}`, `{{~...~}}` whitespace control, `{{trim}}`, and known fields).
pub fn render_story_string(
    params: &StoryStringParams<'_>,
    story_config: &StoryStringConfig,
    instruct: &InstructModeConfig,
    substitute: &dyn Fn(&str) -> String,
) -> String {
    let rendered = eval_handlebars_subset(&story_config.story_string, params, substitute, 0);
    let substituted = substitute(&rendered);
    let trimmed = apply_trim_macro(&substituted);
    let normalized = trimmed.replace('\r', "");
    let mut output = normalized.trim_start_matches('\n').to_string();

    if !output.is_empty()
        && !output.ends_with('\n')
        && story_config.story_string_position != EXTENSION_PROMPT_IN_CHAT
        && (!instruct.enabled || (instruct.wrap && instruct.story_string_suffix.is_empty()))
    {
        output.push('\n');
    }

    output
}

/// Wraps a rendered Story String with Instruct Mode `story_string_prefix` / `story_string_suffix`.
pub fn format_instruct_story_string(
    story_string: &str,
    story_config: &StoryStringConfig,
    instruct: &InstructModeConfig,
    substitute: &dyn Fn(&str) -> String,
) -> String {
    if story_string.is_empty() || !instruct.enabled {
        return story_string.to_string();
    }

    let apply_sequences = story_config.story_string_position != EXTENSION_PROMPT_IN_CHAT;
    let separator = if instruct.wrap { "\n" } else { "" };
    let mut out = story_string.to_string();

    if apply_sequences && !instruct.story_string_prefix.is_empty() {
        let prefix = replace_name_macro(&substitute(&instruct.story_string_prefix), "System");
        out = format!("{prefix}{separator}{out}");
    }

    if apply_sequences && !instruct.story_string_suffix.is_empty() {
        let suffix = substitute(&instruct.story_string_suffix);
        out.push_str(&suffix);
    }

    out
}

/// Formats a single chat message under SillyTavern Instruct Mode (`formatInstructModeChat`).
#[allow(clippy::too_many_arguments)]
pub fn format_instruct_message(
    msg: &TextCompletionMessage,
    instruct: &InstructModeConfig,
    is_group: bool,
    user_name: &str,
    _char_name: &str,
    force_seq: InstructSequenceOverride,
    substitute: &dyn Fn(&str) -> String,
) -> String {
    let is_narrator = msg.role == TextCompletionRole::System || msg.is_system;
    let is_user = !is_narrator && (msg.is_user || msg.role == TextCompletionRole::User);
    let names_behavior = instruct.effective_names_behavior();

    let mut include_names = !is_narrator && names_behavior == NAMES_BEHAVIOR_ALWAYS;
    if !is_narrator
        && names_behavior == NAMES_BEHAVIOR_FORCE
        && ((is_group && msg.name != user_name) || (msg.force_avatar && msg.name != user_name))
    {
        include_names = true;
    }

    let raw_prefix = if is_narrator {
        if instruct.system_same_as_user {
            instruct.input_sequence.as_str()
        } else {
            instruct.system_sequence.as_str()
        }
    } else if is_user {
        match force_seq {
            InstructSequenceOverride::First if !instruct.first_input_sequence.is_empty() => {
                instruct.first_input_sequence.as_str()
            }
            InstructSequenceOverride::Last if !instruct.last_input_sequence.is_empty() => {
                instruct.last_input_sequence.as_str()
            }
            _ => instruct.input_sequence.as_str(),
        }
    } else {
        match force_seq {
            InstructSequenceOverride::First if !instruct.first_output_sequence.is_empty() => {
                instruct.first_output_sequence.as_str()
            }
            InstructSequenceOverride::Last if !instruct.last_output_sequence.is_empty() => {
                instruct.last_output_sequence.as_str()
            }
            _ => instruct.output_sequence.as_str(),
        }
    };

    let raw_suffix = if is_narrator {
        if instruct.system_same_as_user {
            instruct.input_suffix.as_str()
        } else {
            instruct.system_suffix.as_str()
        }
    } else if is_user {
        instruct.input_suffix.as_str()
    } else {
        instruct.output_suffix.as_str()
    };

    let effective_name = if msg.name.is_empty() {
        "System"
    } else {
        msg.name.as_str()
    };

    let prefix = if instruct.macro_replace {
        replace_name_macro(&substitute(raw_prefix), effective_name)
    } else {
        raw_prefix.to_string()
    };

    let mut suffix = if instruct.macro_replace {
        replace_name_macro(&substitute(raw_suffix), effective_name)
    } else {
        raw_suffix.to_string()
    };

    if suffix.is_empty() && instruct.wrap {
        suffix.push('\n');
    }

    let separator = if instruct.wrap { "\n" } else { "" };
    let body = if include_names && !msg.name.is_empty() {
        format!("{}: {}{}", msg.name, msg.text, suffix)
    } else {
        format!("{}{}", msg.text, suffix)
    };

    match (prefix.is_empty(), body.is_empty()) {
        (true, true) => String::new(),
        (true, false) => body,
        (false, true) => prefix,
        (false, false) => format!("{prefix}{separator}{body}"),
    }
}

/// Formats the final Instruct Mode prompt tail line (`formatInstructModePrompt`).
#[allow(clippy::too_many_arguments)]
pub fn format_instruct_prompt_tail(
    speaker_name: &str,
    is_impersonate: bool,
    prompt_bias: &str,
    is_quiet: bool,
    is_quiet_to_loud: bool,
    is_group: bool,
    instruct: &InstructModeConfig,
    substitute: &dyn Fn(&str) -> String,
) -> String {
    let names_behavior = instruct.effective_names_behavior();
    let include_names = !speaker_name.is_empty()
        && (names_behavior == NAMES_BEHAVIOR_ALWAYS
            || (is_group && names_behavior == NAMES_BEHAVIOR_FORCE))
        && !(is_quiet && !is_quiet_to_loud);

    let raw_sequence = if is_impersonate {
        instruct.input_sequence.as_str()
    } else if is_quiet && !is_quiet_to_loud {
        if !instruct.last_system_sequence.is_empty() {
            instruct.last_system_sequence.as_str()
        } else {
            instruct.output_sequence.as_str()
        }
    } else if !instruct.last_output_sequence.is_empty() {
        instruct.last_output_sequence.as_str()
    } else {
        instruct.output_sequence.as_str()
    };

    // Preserve SillyTavern's Mistral trailing-space hack when `last_output_sequence` omits trailing whitespace.
    let mut name_filler = String::new();
    if include_names
        && !instruct.last_output_sequence.is_empty()
        && !instruct.output_sequence.is_empty()
        && raw_sequence == instruct.last_output_sequence
        && instruct
            .output_sequence
            .chars()
            .last()
            .is_some_and(char::is_whitespace)
        && !instruct
            .last_output_sequence
            .chars()
            .last()
            .is_some_and(char::is_whitespace)
        && let Some(ch) = instruct.output_sequence.chars().last()
    {
        name_filler.push(ch);
    }

    let sequence = if instruct.macro_replace {
        let effective_name = if speaker_name.is_empty() {
            "System"
        } else {
            speaker_name
        };
        replace_name_macro(&substitute(raw_sequence), effective_name)
    } else {
        raw_sequence.to_string()
    };

    let separator = if instruct.wrap { "\n" } else { "" };
    let mut text = if include_names {
        format!("{separator}{sequence}{separator}{name_filler}{speaker_name}:")
    } else {
        format!("{separator}{sequence}")
    };

    // Quiet prompt already ends with a newline in wrap mode.
    if is_quiet && !separator.is_empty() && text.starts_with(separator) {
        text = text[separator.len()..].to_string();
    }

    if !is_impersonate && !prompt_bias.is_empty() {
        if include_names {
            text.push_str(prompt_bias);
        } else {
            text.push_str(separator);
            text.push_str(prompt_bias.trim_start());
        }
    }

    let base = if instruct.wrap {
        text.trim_end()
    } else {
        text.as_str()
    };
    if include_names {
        base.to_string()
    } else {
        format!("{base}{separator}")
    }
}

/// Derives deduplicated Text Completion stopping strings (`getStoppingStrings` + `getInstructStoppingSequences`).
#[allow(clippy::too_many_arguments)]
pub fn derive_stop_strings(
    story_config: &StoryStringConfig,
    instruct: &InstructModeConfig,
    user_name: &str,
    char_name: &str,
    is_group: bool,
    group_member_names: &[String],
    is_impersonate: bool,
    is_continue: bool,
    last_chat_is_user: bool,
    custom_stopping_strings: &[String],
    custom_stopping_strings_macro: bool,
    substitute: &dyn Fn(&str) -> String,
) -> Vec<String> {
    let mut result = Vec::<String>::new();

    if story_config.names_as_stop_strings {
        let char_stop = (!char_name.is_empty()).then(|| format!("\n{char_name}:"));
        let user_stop = (!user_name.is_empty()).then(|| format!("\n{user_name}:"));

        if is_impersonate {
            if let Some(ref s) = char_stop {
                result.push(s.clone());
            }
        } else if let Some(ref s) = user_stop {
            result.push(s.clone());
        }

        if let Some(ref s) = user_stop {
            result.push(s.clone());
        }

        if is_continue
            && last_chat_is_user
            && let Some(ref s) = char_stop
        {
            result.push(s.clone());
        }

        if is_group && (!char_name.is_empty() || is_impersonate) {
            for member in group_member_names {
                if !member.is_empty() && member != char_name {
                    result.push(format!("\n{member}:"));
                }
            }
        }
    }

    // Instruct stopping sequences
    if instruct.enabled {
        let mut combined = vec![instruct.stop_sequence.clone()];
        if instruct.sequences_as_stop_strings {
            combined.push(replace_name_macro(&instruct.input_sequence, user_name));
            combined.push(replace_name_macro(&instruct.output_sequence, char_name));
            combined.push(replace_name_macro(
                &instruct.first_output_sequence,
                char_name,
            ));
            combined.push(replace_name_macro(
                &instruct.last_output_sequence,
                char_name,
            ));
            combined.push(replace_name_macro(&instruct.system_sequence, "System"));
            combined.push(replace_name_macro(&instruct.last_system_sequence, "System"));
        }

        let joined = combined.join("\n");
        let mut seen_lines = HashSet::<&str>::new();
        for line in joined.split('\n') {
            if !seen_lines.insert(line) || line.trim().is_empty() {
                continue;
            }
            let wrapped = if instruct.wrap {
                format!("\n{line}")
            } else {
                line.to_string()
            };
            let stop = if instruct.macro_replace {
                substitute(&wrapped)
            } else {
                wrapped
            };
            if !stop.is_empty() {
                result.push(stop);
            }
        }
    }

    if story_config.use_stop_strings {
        if !story_config.chat_start.is_empty() {
            result.push(format!("\n{}", substitute(&story_config.chat_start)));
        }
        if !story_config.example_separator.is_empty() {
            result.push(format!("\n{}", substitute(&story_config.example_separator)));
        }
    }

    for custom in custom_stopping_strings {
        if custom.is_empty() {
            continue;
        }
        let s = if custom_stopping_strings_macro {
            substitute(custom)
        } else {
            custom.clone()
        };
        if !s.is_empty() {
            result.push(s);
        }
    }

    if story_config.single_line {
        result.insert(0, "\n".to_string());
    }

    let mut seen = HashSet::<String>::new();
    result
        .into_iter()
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect()
}

/// Parses `<START>` delimited example dialogue string into blocks (`parseMesExamples`).
pub fn parse_mes_examples(
    examples_str: &str,
    is_instruct: bool,
    story_config: &StoryStringConfig,
    substitute: &dyn Fn(&str) -> String,
) -> Vec<String> {
    if examples_str.is_empty() || examples_str == "<START>" {
        return Vec::new();
    }

    let normalized = if starts_with_start_tag(examples_str) {
        examples_str.to_string()
    } else {
        format!("<START>\n{}", examples_str.trim())
    };

    let example_separator = if story_config.example_separator.is_empty() {
        String::new()
    } else {
        format!("{}\n", substitute(&story_config.example_separator))
    };
    let block_heading = if is_instruct {
        "<START>\n".to_string()
    } else {
        example_separator
    };

    let split_re = Regex::new(r"(?i)<START>").expect("static regex");
    split_re
        .split(&normalized)
        .skip(1)
        .map(|block| format!("{block_heading}{}\n", block.trim()))
        .collect()
}

/// Formats example dialogue blocks according to Instruct Mode (`formatInstructModeExamples`).
#[allow(clippy::too_many_arguments)]
pub fn format_instruct_examples(
    mes_examples_array: &[String],
    user_name: &str,
    char_name: &str,
    is_group: bool,
    group_member_names: &[String],
    story_config: &StoryStringConfig,
    instruct: &InstructModeConfig,
    substitute: &dyn Fn(&str) -> String,
) -> Vec<String> {
    let block_heading = if story_config.example_separator.is_empty() {
        String::new()
    } else {
        format!("{}\n", substitute(&story_config.example_separator))
    };
    let start_line_re = Regex::new(r"(?i)<START>\n").expect("static regex");

    if instruct.skip_examples {
        return mes_examples_array
            .iter()
            .map(|item| {
                start_line_re
                    .replace(item, block_heading.as_str())
                    .into_owned()
            })
            .collect();
    }

    let names_behavior = instruct.effective_names_behavior();
    let include_names = names_behavior == NAMES_BEHAVIOR_ALWAYS;
    let include_group_names = is_group
        && (names_behavior == NAMES_BEHAVIOR_ALWAYS || names_behavior == NAMES_BEHAVIOR_FORCE);

    let mut input_prefix = instruct.input_sequence.clone();
    let mut output_prefix = instruct.output_sequence.clone();
    let mut input_suffix = instruct.input_suffix.clone();
    let mut output_suffix = instruct.output_suffix.clone();

    if instruct.macro_replace {
        input_prefix = replace_name_macro(&substitute(&input_prefix), user_name);
        output_prefix = replace_name_macro(&substitute(&output_prefix), char_name);
        input_suffix = replace_name_macro(&substitute(&input_suffix), user_name);
        output_suffix = replace_name_macro(&substitute(&output_suffix), char_name);

        if input_suffix.is_empty() && instruct.wrap {
            input_suffix.push('\n');
        }
        if output_suffix.is_empty() && instruct.wrap {
            output_suffix.push('\n');
        }
    }

    let separator = if instruct.wrap { "\n" } else { "" };
    let start_tag_re = Regex::new(r"(?i)<START>").expect("static regex");
    let mut formatted_examples = Vec::<String>::new();

    for item in mes_examples_array {
        let cleaned = start_tag_re
            .replace(item, "{Example Dialogue:}")
            .replace('\r', "");
        let parsed = parse_example_into_individual(
            &cleaned,
            include_group_names,
            user_name,
            char_name,
            is_group,
            group_member_names,
        );
        if parsed.is_empty() {
            continue;
        }
        if !block_heading.is_empty() {
            formatted_examples.push(block_heading.clone());
        }
        for (is_example_user, content) in parsed {
            let include_this_name = !include_group_names
                && (include_names || (names_behavior == NAMES_BEHAVIOR_FORCE && is_example_user));
            let prefix = if is_example_user {
                &input_prefix
            } else {
                &output_prefix
            };
            let suffix = if is_example_user {
                &input_suffix
            } else {
                &output_suffix
            };
            let speaker = if is_example_user {
                user_name
            } else {
                char_name
            };
            let message_content = if include_this_name && !speaker.is_empty() {
                format!("{speaker}: {content}")
            } else {
                content
            };
            let body = format!("{message_content}{suffix}");
            let formatted = match (prefix.is_empty(), body.is_empty()) {
                (true, true) => String::new(),
                (true, false) => body,
                (false, true) => prefix.clone(),
                (false, false) => format!("{prefix}{separator}{body}"),
            };
            formatted_examples.push(formatted);
        }
    }

    if formatted_examples.is_empty() {
        return mes_examples_array
            .iter()
            .map(|item| {
                start_line_re
                    .replace(item, block_heading.as_str())
                    .into_owned()
            })
            .collect();
    }

    formatted_examples
}

/// Optional hard upper bounds applied during pure-domain prompt assembly so callers running
/// an exact tokenizer budget loop can deterministically tighten unpinned examples and chat
/// history without re-evaluating templates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TextCompletionAssemblyOverrides {
    /// Maximum number of unpinned example blocks allowed (`None` = budget-only).
    pub max_examples: Option<usize>,
    /// Maximum number of non-injected chat history messages allowed (`None` = budget-only).
    pub max_history_messages: Option<usize>,
}

/// Full pure-domain SillyTavern Text Completion prompt assembler.
pub fn assemble_text_completion_prompt(
    input: &AssembleTextCompletionInput,
    substitute: &dyn Fn(&str) -> String,
    count_tokens: &dyn Fn(&str) -> usize,
) -> AssembledTextCompletionPrompt {
    assemble_text_completion_prompt_with_overrides(
        input,
        TextCompletionAssemblyOverrides::default(),
        substitute,
        count_tokens,
    )
}

/// Full pure-domain SillyTavern Text Completion prompt assembler with optional deterministic
/// upper bounds on unpinned examples and non-injected chat history messages.
pub fn assemble_text_completion_prompt_with_overrides(
    input: &AssembleTextCompletionInput,
    overrides: TextCompletionAssemblyOverrides,
    substitute: &dyn Fn(&str) -> String,
    count_tokens: &dyn Fn(&str) -> usize,
) -> AssembledTextCompletionPrompt {
    let is_instruct = input.instruct.enabled;
    let is_continue = input.generation_type == TextCompletionGenerationType::Continue;
    let is_impersonate = input.generation_type == TextCompletionGenerationType::Impersonate;
    let is_quiet_type = input.generation_type == TextCompletionGenerationType::Quiet;

    let mut effective_force_name2 = input.force_name2
        || input.story_config.always_force_name2
        || (!input.prompt_bias.is_empty() && !input.is_user_prompt_bias);
    if is_impersonate {
        effective_force_name2 = false;
    }

    // 1. Compute usable prompt budget with CFG overhead deduction.
    let base_prompt_budget = input.max_context.saturating_sub(input.max_response);
    let active_cfg = input.cfg.as_ref().filter(|cfg| cfg.is_active());
    let (cfg_positive_val, cfg_negative_val, cfg_overhead_tokens) = if let Some(cfg) = active_cfg {
        let pos = cfg
            .positive_prompt
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(substitute)
            .unwrap_or_default();
        let neg = cfg
            .negative_prompt
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(substitute)
            .unwrap_or_default();
        let overhead = if !pos.is_empty() || !neg.is_empty() {
            count_tokens(&pos).max(count_tokens(&neg))
        } else {
            0
        };
        (pos, neg, overhead)
    } else {
        (String::new(), String::new(), 0)
    };
    let max_prompt_tokens = base_prompt_budget.saturating_sub(cfg_overhead_tokens);

    // 2. Parse & format example dialogue (WI EMTop + Character + WI EMBottom).
    let mut examples_before = Vec::<String>::new();
    for ex in &input.world_info_examples_before {
        if ex.is_empty() {
            continue;
        }
        let cleaned = parse_mes_examples(ex, is_instruct, &input.story_config, substitute);
        let mut combined = cleaned;
        combined.extend(examples_before);
        examples_before = combined;
    }
    let char_examples = parse_mes_examples(
        &input.character_mes_examples,
        is_instruct,
        &input.story_config,
        substitute,
    );
    let mut examples_after = Vec::<String>::new();
    for ex in &input.world_info_examples_after {
        if ex.is_empty() {
            continue;
        }
        examples_after.extend(parse_mes_examples(
            ex,
            is_instruct,
            &input.story_config,
            substitute,
        ));
    }

    let mut mes_examples_array =
        Vec::with_capacity(examples_before.len() + char_examples.len() + examples_after.len());
    mes_examples_array.extend(examples_before);
    mes_examples_array.extend(char_examples);
    mes_examples_array.extend(examples_after);

    let mes_examples_raw_joined = mes_examples_array.concat();
    if is_instruct && !mes_examples_array.is_empty() {
        mes_examples_array = format_instruct_examples(
            &mes_examples_array,
            &input.user_name,
            &input.char_name,
            input.is_group,
            &input.group_member_names,
            &input.story_config,
            &input.instruct,
            substitute,
        );
    }
    let mes_examples_joined = mes_examples_array.concat();

    // 3. Collect BEFORE_PROMPT and IN_PROMPT extension anchors.
    let anchor_before = collect_extension_prompt_text(
        &input.extension_prompts,
        EXTENSION_PROMPT_BEFORE_PROMPT,
        None,
        None,
        substitute,
    );
    let anchor_after = collect_extension_prompt_text(
        &input.extension_prompts,
        EXTENSION_PROMPT_IN_PROMPT,
        None,
        None,
        substitute,
    );

    // 4. Render Story String + optional Instruct Story String prefix/suffix.
    let story_params = StoryStringParams {
        system: &input.system_prompt,
        wi_before: &input.world_info_before,
        wi_after: &input.world_info_after,
        description: &input.description,
        personality: &input.personality,
        scenario: &input.scenario,
        persona: &input.persona,
        char_name: &input.char_name,
        user_name: &input.user_name,
        anchor_before: anchor_before.trim(),
        anchor_after: anchor_after.trim(),
        mes_examples: &mes_examples_joined,
        mes_examples_raw: &mes_examples_raw_joined,
    };
    let story_string = render_story_string(
        &story_params,
        &input.story_config,
        &input.instruct,
        substitute,
    );
    let mut combined_story_string = if is_instruct {
        format_instruct_story_string(
            &story_string,
            &input.story_config,
            &input.instruct,
            substitute,
        )
    } else {
        story_string.clone()
    };

    // Prepare effective extension prompts (injecting Story String in-chat if configured).
    let mut effective_extensions: Vec<TextCompletionExtensionPrompt> = input
        .extension_prompts
        .iter()
        .filter(|p| p.identifier != "story_string")
        .cloned()
        .collect();
    if input.story_config.story_string_position == EXTENSION_PROMPT_IN_CHAT
        && !combined_story_string.is_empty()
    {
        effective_extensions.push(TextCompletionExtensionPrompt {
            identifier: "story_string".to_string(),
            value: combined_story_string,
            position: EXTENSION_PROMPT_IN_CHAT,
            depth: input.story_config.story_string_depth,
            role: input.story_config.story_string_role,
            scan: false,
        });
        combined_story_string = String::new();
    }

    if input.story_config.strip_examples {
        mes_examples_array.clear();
    }

    // 5. Build core_chat, handle Swipe pop, inject in-chat depth prompts & post-history/jailbreak.
    let mut core_chat: Vec<CoreChatEntry> = input
        .history
        .iter()
        .cloned()
        .map(|msg| CoreChatEntry {
            msg,
            injected: false,
            injection_id: None,
        })
        .collect();

    if !input.swipe_already_trimmed
        && input.generation_type == TextCompletionGenerationType::Swipe
        && !core_chat.is_empty()
    {
        core_chat.pop();
    }

    let original_chat_len = core_chat.len();
    let last_chat_is_user = core_chat
        .last()
        .is_some_and(|entry| entry.msg.is_user && !entry.msg.is_system);

    let mut injected_indices = do_chat_inject(
        &mut core_chat,
        &effective_extensions,
        &input.user_name,
        &input.char_name,
        is_continue,
        substitute,
    );

    if input.sysprompt.enabled && !input.jailbreak.is_empty() {
        let jb_entry = CoreChatEntry {
            msg: TextCompletionMessage {
                role: TextCompletionRole::User,
                name: String::new(),
                text: input.jailbreak.clone(),
                is_user: true,
                is_system: false,
                is_example: false,
                force_avatar: false,
                original_index: None,
            },
            injected: true,
            injection_id: Some("post_history_instructions".to_string()),
        };
        if is_continue && !core_chat.is_empty() {
            let insert_pos = core_chat.len() - 1;
            core_chat.insert(insert_pos, jb_entry);
            for idx in &mut injected_indices {
                if *idx >= 1 {
                    *idx += 1;
                }
            }
            injected_indices.push(1);
        } else {
            core_chat.push(jb_entry);
            for idx in &mut injected_indices {
                *idx += 1;
            }
            injected_indices.push(0);
        }
    }

    // 6. Format history into reversed `chat2` array (index 0 = newest).
    let last_user_idx = core_chat
        .iter()
        .rposition(|entry| entry.msg.is_user && !entry.msg.is_system);
    let mut chat2: Vec<FormattedChatSlot> = vec![FormattedChatSlot::empty(); core_chat.len()];
    let mut user_message_indices = Vec::<usize>::new();

    for (j, entry) in core_chat.iter().enumerate() {
        let rev_i = core_chat.len() - 1 - j;
        let mut force_seq = InstructSequenceOverride::None;
        if j == 0 && is_instruct {
            force_seq = InstructSequenceOverride::First;
        }
        if Some(j) == last_user_idx && is_instruct && !is_impersonate {
            force_seq = InstructSequenceOverride::Last;
        }

        let formatted = if rev_i == 0 && is_continue {
            format_continue_tail_item(
                &entry.msg,
                is_instruct,
                &input.instruct,
                input.is_group,
                &input.user_name,
                &input.char_name,
                substitute,
            )
        } else {
            format_history_item(
                &entry.msg,
                is_instruct,
                &input.instruct,
                input.is_group,
                &input.user_name,
                &input.char_name,
                force_seq,
                substitute,
            )
        };

        if entry.msg.is_user && !entry.msg.is_system {
            user_message_indices.push(rev_i);
        }

        chat2[rev_i] = FormattedChatSlot {
            text: formatted,
            injected: entry.injected,
            injection_id: entry.injection_id.clone(),
            original_index: entry.msg.original_index,
            is_placeholder: false,
        };
    }

    // 7. User alignment message (Instruct Mode only).
    let add_user_alignment = is_instruct && !input.instruct.user_alignment_message.is_empty();
    let user_alignment_message = if add_user_alignment {
        let alignment_msg = TextCompletionMessage {
            role: TextCompletionRole::User,
            name: input.user_name.clone(),
            text: substitute(&input.instruct.user_alignment_message),
            is_user: true,
            is_system: false,
            is_example: false,
            force_avatar: false,
            original_index: None,
        };
        format_instruct_message(
            &alignment_msg,
            &input.instruct,
            input.is_group,
            &input.user_name,
            &input.char_name,
            InstructSequenceOverride::First,
            substitute,
        )
    } else {
        String::new()
    };

    if chat2.is_empty() {
        chat2.push(FormattedChatSlot {
            text: String::new(),
            injected: false,
            injection_id: None,
            original_index: None,
            is_placeholder: true,
        });
    }

    // Extract continue cycle_prompt when continuing past the first message.
    let mut cycle_prompt = String::new();
    let mut continued_slot: Option<FormattedChatSlot> = None;
    if is_continue && chat2.len() > 1 {
        let removed = chat2.remove(0);
        cycle_prompt = removed.text.clone();
        continued_slot = Some(removed);
        injected_indices = injected_indices
            .into_iter()
            .filter_map(|idx| idx.checked_sub(1))
            .collect();
        user_message_indices = user_message_indices
            .into_iter()
            .filter_map(|idx| idx.checked_sub(1))
            .collect();
    }

    // Preserve continue tail semantics while honoring an explicit zero-history cap when even
    // the final continued message alone exceeds the exact token budget.
    if continued_slot
        .as_ref()
        .is_some_and(|s| !s.injected && !s.is_placeholder)
        && overrides.max_history_messages == Some(0)
    {
        cycle_prompt.clear();
        continued_slot = None;
    }
    let continued_history_count = usize::from(
        continued_slot
            .as_ref()
            .is_some_and(|s| !s.injected && !s.is_placeholder),
    );
    let chat2_history_cap = overrides
        .max_history_messages
        .map(|cap| cap.saturating_sub(continued_history_count));

    let chat_separator = if input.story_config.chat_start.is_empty() {
        String::new()
    } else {
        format!("{}\n", substitute(&input.story_config.chat_start))
    };

    let build_tail_line = |base_last: &str| -> String {
        let mut out = base_last.to_string();
        let quiet_text = input.quiet_prompt.as_deref().unwrap_or("");
        let has_quiet = !quiet_text.is_empty();

        if has_quiet {
            if is_instruct {
                let quiet_msg = TextCompletionMessage {
                    role: TextCompletionRole::System,
                    name: input.user_name.clone(),
                    text: quiet_text.to_string(),
                    is_user: false,
                    is_system: true,
                    is_example: false,
                    force_avatar: false,
                    original_index: None,
                };
                out.push_str(&format_instruct_message(
                    &quiet_msg,
                    &input.instruct,
                    input.is_group,
                    &input.user_name,
                    &input.char_name,
                    InstructSequenceOverride::None,
                    substitute,
                ));
            } else {
                out.push('\n');
                out.push_str(quiet_text);
                if !input.quiet_to_loud {
                    return out;
                }
            }
        }

        if is_instruct && !is_continue {
            let speaker = if has_quiet && !input.quiet_to_loud && !is_impersonate {
                input.quiet_name.as_deref().unwrap_or("System")
            } else if is_impersonate {
                input.user_name.as_str()
            } else {
                input.char_name.as_str()
            };
            let is_quiet = has_quiet && is_quiet_type;
            out.push_str(&format_instruct_prompt_tail(
                speaker,
                is_impersonate,
                &input.prompt_bias,
                is_quiet,
                input.quiet_to_loud,
                input.is_group,
                &input.instruct,
                substitute,
            ));
        }

        if !is_instruct && is_impersonate && !is_continue && !input.user_name.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&input.user_name);
            out.push(':');
        }

        let is_continuing_on_first_message = original_chat_len == 1 && is_continue;
        if !is_instruct
            && effective_force_name2
            && !is_continuing_on_first_message
            && !input.char_name.is_empty()
        {
            let name_prefix = format!("{}:", input.char_name);
            let should_append = if !is_continue {
                true
            } else {
                !last_chat_is_user && !cycle_prompt.starts_with(&name_prefix)
            };
            if should_append {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&name_prefix);
            }
        }

        out
    };

    let mut examples_string = if input.story_config.pin_examples {
        mes_examples_array.concat()
    } else {
        String::new()
    };
    let tail_preview = build_tail_line("");

    let base_count = |ex_str: &str, chat_str: &str| -> usize {
        let mut combined = String::with_capacity(
            combined_story_string.len()
                + ex_str.len()
                + user_alignment_message.len()
                + chat_str.len()
                + tail_preview.len()
                + cycle_prompt.len(),
        );
        combined.push_str(&combined_story_string);
        combined.push_str(ex_str);
        combined.push_str(&user_alignment_message);
        combined.push_str(chat_str);
        combined.push_str(&tail_preview);
        combined.push_str(&cycle_prompt);
        count_tokens(&combined.replace('\r', "")) + input.token_padding
    };

    // 8. Token-budgeted selection: pre-allocate injected slots, then newest->oldest chat history.
    let mut selected: Vec<Option<FormattedChatSlot>> = vec![None; chat2.len()];
    let mut chat_string = chat_separator.clone();
    let mut token_count = base_count(&examples_string, &chat_string);
    let mut last_added_index: usize = 0;

    for &idx in &injected_indices {
        let Some(slot) = chat2.get(idx) else {
            continue;
        };
        if selected[idx].is_some() {
            continue;
        }
        let item_tokens = count_tokens(&slot.text.replace('\r', ""));
        if token_count + item_tokens < max_prompt_tokens {
            token_count += item_tokens;
            chat_string.push_str(&slot.text);
            selected[idx] = Some(slot.clone());
            last_added_index = last_added_index.max(idx);
        } else {
            break;
        }
    }

    let mut non_injected_added = 0usize;
    for (i, slot) in chat2.iter().enumerate() {
        if selected[i].is_some() {
            continue;
        }
        let is_history_msg = !slot.injected && !slot.is_placeholder;
        if is_history_msg
            && let Some(cap) = chat2_history_cap
            && non_injected_added >= cap
        {
            break;
        }
        let item_tokens = count_tokens(&slot.text.replace('\r', ""));
        if token_count + item_tokens < max_prompt_tokens {
            token_count += item_tokens;
            chat_string.push_str(&slot.text);
            selected[i] = Some(slot.clone());
            last_added_index = last_added_index.max(i);
            if is_history_msg {
                non_injected_added += 1;
            }
        } else {
            break;
        }
    }

    let stopped_at_user = user_message_indices.contains(&last_added_index);
    if add_user_alignment && !stopped_at_user {
        chat_string = format!("{user_alignment_message}{chat_string}");
        selected.push(Some(FormattedChatSlot {
            text: user_alignment_message.clone(),
            injected: true,
            injection_id: Some("user_alignment_message".to_string()),
            original_index: None,
            is_placeholder: false,
        }));
    }

    let mut arr_mes: Vec<FormattedChatSlot> = selected.into_iter().flatten().collect();

    // 9. Fill unpinned example dialogue with remaining budget.
    let mut count_exm_add: usize = if input.story_config.pin_examples {
        mes_examples_array.len()
    } else {
        0
    };
    if !input.story_config.pin_examples {
        let example_cap = overrides
            .max_examples
            .map_or(mes_examples_array.len(), |cap| {
                cap.min(mes_examples_array.len())
            });
        let mut ex_tokens = base_count(&examples_string, &chat_string);
        for example in mes_examples_array.iter().take(example_cap) {
            ex_tokens += count_tokens(&example.replace('\r', ""));
            examples_string.push_str(example);
            if ex_tokens < max_prompt_tokens {
                count_exm_add += 1;
            } else {
                break;
            }
        }
    }

    // 10. Reverse back into chronological order and apply tail formatting.
    arr_mes.reverse();
    let mut mes_send: Vec<MesSendItem> = arr_mes
        .into_iter()
        .map(|slot| MesSendItem {
            message: slot.text,
            extension_prefixes: Vec::new(),
            injected: slot.injected,
            injection_id: slot.injection_id,
            original_index: slot.original_index,
            is_placeholder: slot.is_placeholder,
        })
        .collect();
    if let Some(last) = mes_send.last_mut()
        && !is_continue
        && (!is_instruct || (input.instruct.wrap && !is_quiet_type))
        && let Some(stripped) = last.message.strip_suffix('\n')
    {
        last.message = stripped.to_string();
    }

    // Ensure at least one slot exists for tail/CFG/bias attachment.
    if mes_send.is_empty() {
        mes_send.push(MesSendItem {
            message: String::new(),
            extension_prefixes: Vec::new(),
            injected: false,
            injection_id: None,
            original_index: None,
            is_placeholder: true,
        });
    }

    // For continue mode with cycle_prompt, verify total size and trim examples then oldest history.
    if !cycle_prompt.is_empty() {
        loop {
            let exm_str = if input.story_config.pin_examples {
                mes_examples_array.concat()
            } else {
                mes_examples_array[..count_exm_add].concat()
            };
            let mut probe_mes_send = mes_send.clone();
            if let Some(last) = probe_mes_send.last_mut() {
                last.message = build_tail_line(&last.message);
            }
            let joint: String = probe_mes_send.iter().map(|m| m.message.as_str()).collect();
            let probe = format!(
                "{combined_story_string}{exm_str}{chat_separator}{joint}\n{tail_preview}{cycle_prompt}"
            )
            .replace('\r', "");
            let total = count_tokens(&probe) + input.token_padding;
            if total <= max_prompt_tokens {
                break;
            }
            if !input.story_config.pin_examples && count_exm_add > 0 {
                count_exm_add -= 1;
            } else if mes_send.len() > 1 {
                mes_send.remove(0);
            } else {
                break;
            }
        }
    }

    let mes_exm_string = if input.story_config.pin_examples {
        mes_examples_array.concat()
    } else {
        mes_examples_array[..count_exm_add].concat()
    };

    // Snapshot pre-tail messages for provenance before mutating the last message with tail line.
    let history_message_count = mes_send
        .iter()
        .filter(|m| !m.injected && !m.is_placeholder)
        .count()
        + usize::from(
            continued_slot
                .as_ref()
                .is_some_and(|s| !s.injected && !s.is_placeholder),
        );

    let pre_tail_last_len = mes_send.last().map(|m| m.message.len()).unwrap_or(0);
    if let Some(last) = mes_send.last_mut() {
        last.message = build_tail_line(&last.message);
    }
    let appended_tail_str = mes_send
        .last()
        .map(|m| m.message[pre_tail_last_len.min(m.message.len())..].to_string())
        .unwrap_or_default();

    // 11. Build final positive & negative combined prompts.
    let combine_prompt = |is_negative: bool| -> String {
        let mut final_mes_send = mes_send.clone();

        if let Some(cfg) = active_cfg {
            let cfg_val = if is_negative {
                cfg_negative_val.as_str()
            } else {
                cfg_positive_val.as_str()
            };
            if !cfg_val.is_empty() {
                if cfg.insertion_depth == 0 {
                    if let Some(last) = final_mes_send.last_mut() {
                        let needs_space = last
                            .message
                            .chars()
                            .last()
                            .is_some_and(|ch| !ch.is_whitespace());
                        if needs_space {
                            last.message.push(' ');
                        }
                        last.message.push_str(cfg_val);
                    }
                } else {
                    let target_idx = final_mes_send.len().saturating_sub(cfg.insertion_depth);
                    if let Some(target) = final_mes_send.get_mut(target_idx) {
                        target.extension_prefixes.push(format!("{cfg_val}\n"));
                    }
                }
            }
        }

        if !is_instruct
            && !is_impersonate
            && !input.prompt_bias.trim().is_empty()
            && let Some(last) = final_mes_send.last_mut()
        {
            let needs_space = last
                .message
                .chars()
                .last()
                .is_some_and(|ch| !ch.is_whitespace());
            if needs_space {
                last.message.push(' ');
            }
            last.message.push_str(input.prompt_bias.trim_start());
        }

        let mut mes_send_string = String::new();
        for item in &final_mes_send {
            for prefix in &item.extension_prefixes {
                mes_send_string.push_str(prefix);
            }
            mes_send_string.push_str(&item.message);
        }

        let mut combined = String::with_capacity(
            combined_story_string.len()
                + mes_exm_string.len()
                + chat_separator.len()
                + mes_send_string.len()
                + cycle_prompt.len(),
        );
        combined.push_str(&combined_story_string);
        combined.push_str(&mes_exm_string);
        combined.push_str(&chat_separator);
        combined.push_str(&mes_send_string);
        combined.push_str(&cycle_prompt);

        let cleaned = combined.replace('\r', "");
        if input.story_config.collapse_newlines {
            collapse_newlines(&cleaned)
        } else {
            cleaned
        }
    };

    let prompt = combine_prompt(false);
    let (positive_prompt, negative_prompt, cfg_guidance_scale) = if let Some(cfg) = active_cfg {
        (
            Some(prompt.clone()),
            Some(combine_prompt(true)),
            Some(cfg.guidance_scale),
        )
    } else {
        (None, None, None)
    };

    let stop_strings = derive_stop_strings(
        &input.story_config,
        &input.instruct,
        &input.user_name,
        &input.char_name,
        input.is_group,
        &input.group_member_names,
        is_impersonate,
        is_continue,
        last_chat_is_user,
        &input.custom_stopping_strings,
        input.custom_stopping_strings_macro,
        substitute,
    );

    // 12. Build structured provenance breakdown.
    let mut segments = Vec::<TextCompletionProvenanceSegment>::new();
    let story_string_tokens = if combined_story_string.is_empty() {
        0
    } else {
        let tok = count_tokens(&combined_story_string);
        segments.push(TextCompletionProvenanceSegment {
            segment: TextCompletionSegmentKind::StaticStoryString,
            identifier: "story_string".to_string(),
            label: "Story String".to_string(),
            tokens: tok,
            cache_pinned: true,
            message_index: None,
        });
        tok
    };

    let examples_tokens = if mes_exm_string.is_empty() {
        0
    } else {
        let tok = count_tokens(&mes_exm_string);
        segments.push(TextCompletionProvenanceSegment {
            segment: TextCompletionSegmentKind::StaticExamples,
            identifier: "mes_examples".to_string(),
            label: "Example Dialogue".to_string(),
            tokens: tok,
            cache_pinned: true,
            message_index: None,
        });
        tok
    };

    let mut history_tokens = 0usize;
    let last_idx = mes_send.len().saturating_sub(1);
    for (idx, item) in mes_send.iter().enumerate() {
        if item.is_placeholder {
            continue;
        }
        let base_slice = if idx == last_idx {
            &item.message[..pre_tail_last_len.min(item.message.len())]
        } else {
            item.message.as_str()
        };
        if base_slice.is_empty() {
            continue;
        }
        let tok = count_tokens(base_slice);
        history_tokens += tok;
        if item.injected {
            let id = item
                .injection_id
                .clone()
                .unwrap_or_else(|| format!("injection:{idx}"));
            segments.push(TextCompletionProvenanceSegment {
                segment: TextCompletionSegmentKind::HistoryInjection,
                identifier: id.clone(),
                label: id,
                tokens: tok,
                cache_pinned: false,
                message_index: None,
            });
        } else {
            let msg_idx = item.original_index.unwrap_or(idx);
            segments.push(TextCompletionProvenanceSegment {
                segment: TextCompletionSegmentKind::HistoryChat,
                identifier: format!("chat:{msg_idx}"),
                label: format!("Message #{msg_idx}"),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(msg_idx),
            });
        }
    }
    if let Some(ref continued) = continued_slot
        && !continued.text.is_empty()
    {
        let tok = count_tokens(&continued.text);
        history_tokens += tok;
        let msg_idx = continued
            .original_index
            .unwrap_or(original_chat_len.saturating_sub(1));
        segments.push(TextCompletionProvenanceSegment {
            segment: TextCompletionSegmentKind::HistoryChat,
            identifier: format!("chat:{msg_idx}"),
            label: format!("Message #{msg_idx}"),
            tokens: tok,
            cache_pinned: true,
            message_index: Some(msg_idx),
        });
    }

    let mut ephemeral_tail_tokens = 0usize;
    if !appended_tail_str.is_empty() {
        let tok = count_tokens(&appended_tail_str);
        ephemeral_tail_tokens += tok;
        segments.push(TextCompletionProvenanceSegment {
            segment: TextCompletionSegmentKind::EphemeralTail,
            identifier: "prompt_tail".to_string(),
            label: "Generation Tail".to_string(),
            tokens: tok,
            cache_pinned: false,
            message_index: None,
        });
    }
    if !is_instruct && !is_impersonate && !input.prompt_bias.trim().is_empty() {
        let tok = count_tokens(input.prompt_bias.trim());
        ephemeral_tail_tokens += tok;
        segments.push(TextCompletionProvenanceSegment {
            segment: TextCompletionSegmentKind::EphemeralTail,
            identifier: "prompt_bias".to_string(),
            label: "Prompt Bias".to_string(),
            tokens: tok,
            cache_pinned: false,
            message_index: None,
        });
    }
    if active_cfg.is_some() && !cfg_positive_val.is_empty() {
        let tok = count_tokens(&cfg_positive_val);
        ephemeral_tail_tokens += tok;
        segments.push(TextCompletionProvenanceSegment {
            segment: TextCompletionSegmentKind::EphemeralTail,
            identifier: "cfg_positive".to_string(),
            label: "CFG Prompt".to_string(),
            tokens: tok,
            cache_pinned: false,
            message_index: None,
        });
    }

    let prompt_tokens = count_tokens(&prompt);

    AssembledTextCompletionPrompt {
        prompt,
        stop_strings,
        positive_prompt,
        negative_prompt,
        cfg_guidance_scale,
        prompt_tokens,
        max_prompt_tokens,
        cfg_overhead_tokens,
        story_string,
        story_string_tokens,
        examples_tokens,
        history_tokens,
        ephemeral_tail_tokens,
        history_message_count,
        included_examples_count: count_exm_add,
        segments,
    }
}

// =============================================================================
// Internal helpers
// =============================================================================

#[derive(Debug, Clone)]
struct CoreChatEntry {
    msg: TextCompletionMessage,
    injected: bool,
    injection_id: Option<String>,
}

#[derive(Debug, Clone)]
struct FormattedChatSlot {
    text: String,
    injected: bool,
    injection_id: Option<String>,
    original_index: Option<usize>,
    is_placeholder: bool,
}

impl FormattedChatSlot {
    fn empty() -> Self {
        Self {
            text: String::new(),
            injected: false,
            injection_id: None,
            original_index: None,
            is_placeholder: false,
        }
    }
}

#[derive(Debug, Clone)]
struct MesSendItem {
    message: String,
    extension_prefixes: Vec<String>,
    injected: bool,
    injection_id: Option<String>,
    original_index: Option<usize>,
    is_placeholder: bool,
}

fn starts_with_start_tag(s: &str) -> bool {
    s.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("<START>"))
}

#[allow(clippy::too_many_arguments)]
fn format_history_item(
    msg: &TextCompletionMessage,
    is_instruct: bool,
    instruct: &InstructModeConfig,
    is_group: bool,
    user_name: &str,
    char_name: &str,
    force_seq: InstructSequenceOverride,
    substitute: &dyn Fn(&str) -> String,
) -> String {
    if is_instruct {
        return format_instruct_message(
            msg, instruct, is_group, user_name, char_name, force_seq, substitute,
        );
    }

    let is_narrator = msg.role == TextCompletionRole::System || msg.is_system;
    let item_name = if msg.is_user || !msg.name.is_empty() {
        msg.name.as_str()
    } else {
        char_name
    };

    if !is_narrator && !msg.name.is_empty() {
        format!("{item_name}: {}\n", msg.text)
    } else {
        format!("{}\n", msg.text)
    }
}

fn format_continue_tail_item(
    msg: &TextCompletionMessage,
    is_instruct: bool,
    instruct: &InstructModeConfig,
    is_group: bool,
    user_name: &str,
    char_name: &str,
    substitute: &dyn Fn(&str) -> String,
) -> String {
    let mut marked = msg.clone();
    marked.text = format!(
        "{}{}",
        msg.text.replace(CONTINUE_FORMAT_TOKEN, ""),
        CONTINUE_FORMAT_TOKEN
    );
    let formatted = format_history_item(
        &marked,
        is_instruct,
        instruct,
        is_group,
        user_name,
        char_name,
        if is_instruct {
            InstructSequenceOverride::Last
        } else {
            InstructSequenceOverride::None
        },
        substitute,
    );
    if let Some(pos) = formatted.rfind(CONTINUE_FORMAT_TOKEN) {
        formatted[..pos].to_string()
    } else {
        formatted.trim_end_matches('\n').to_string()
    }
}

fn collect_extension_prompt_text(
    prompts: &[TextCompletionExtensionPrompt],
    position: i32,
    depth: Option<usize>,
    role: Option<u8>,
    substitute: &dyn Fn(&str) -> String,
) -> String {
    let mut matching: Vec<&TextCompletionExtensionPrompt> = prompts
        .iter()
        .filter(|p| p.position == position && !p.value.is_empty())
        .filter(|p| depth.is_none_or(|d| p.depth == d))
        .filter(|p| role.is_none_or(|r| p.role == r))
        .collect();
    matching.sort_by(|a, b| a.identifier.cmp(&b.identifier));
    let joined: String = matching
        .iter()
        .map(|p| p.value.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if joined.is_empty() {
        String::new()
    } else {
        substitute(&joined)
    }
}

fn do_chat_inject(
    core_chat: &mut Vec<CoreChatEntry>,
    extensions: &[TextCompletionExtensionPrompt],
    user_name: &str,
    char_name: &str,
    is_continue: bool,
    substitute: &dyn Fn(&str) -> String,
) -> Vec<usize> {
    let mut depths: Vec<usize> = extensions
        .iter()
        .filter(|p| p.position == EXTENSION_PROMPT_IN_CHAT && !p.value.is_empty())
        .map(|p| p.depth)
        .collect();
    if depths.is_empty() {
        return Vec::new();
    }
    depths.sort_unstable();
    depths.dedup();

    core_chat.reverse();
    let mut total_inserted = 0usize;
    let mut injected_markers = Vec::<usize>::new();

    for depth in depths {
        let roles = [
            EXTENSION_ROLE_SYSTEM,
            EXTENSION_ROLE_USER,
            EXTENSION_ROLE_ASSISTANT,
        ];
        let mut role_entries = Vec::<CoreChatEntry>::new();

        for role in roles {
            let text = collect_extension_prompt_text(
                extensions,
                EXTENSION_PROMPT_IN_CHAT,
                Some(depth),
                Some(role),
                substitute,
            );
            let text = text.trim_start().to_string();
            if text.is_empty() {
                continue;
            }
            let (msg_role, name, is_user, is_system) = match role {
                EXTENSION_ROLE_USER => {
                    (TextCompletionRole::User, user_name.to_string(), true, false)
                }
                EXTENSION_ROLE_ASSISTANT => (
                    TextCompletionRole::Assistant,
                    char_name.to_string(),
                    false,
                    false,
                ),
                _ => (TextCompletionRole::System, String::new(), false, true),
            };
            role_entries.push(CoreChatEntry {
                msg: TextCompletionMessage {
                    role: msg_role,
                    name,
                    text,
                    is_user,
                    is_system,
                    is_example: false,
                    force_avatar: false,
                    original_index: None,
                },
                injected: true,
                injection_id: Some(format!("in_chat_d{depth}_r{role}")),
            });
        }

        if !role_entries.is_empty() {
            let effective_depth = if is_continue && depth == 0 { 1 } else { depth };
            let inject_idx = (effective_depth + total_inserted).min(core_chat.len());
            let count = role_entries.len();
            // Shift previously recorded indices that sit at or after `inject_idx`.
            for prev in &mut injected_markers {
                if *prev >= inject_idx {
                    *prev += count;
                }
            }
            for offset in 0..count {
                injected_markers.push(inject_idx + offset);
            }
            core_chat.splice(inject_idx..inject_idx, role_entries);
            total_inserted += count;
        }
    }

    core_chat.reverse();
    injected_markers
}

fn parse_example_into_individual(
    message_example_string: &str,
    append_names_for_group: bool,
    user_name: &str,
    char_name: &str,
    is_group: bool,
    group_names: &[String],
) -> Vec<(bool, String)> {
    let lines: Vec<&str> = message_example_string.split('\n').collect();
    let user_prefix = format!("{user_name}:");
    let char_prefix = format!("{char_name}:");
    let group_prefixes: Vec<(&str, String)> = group_names
        .iter()
        .filter(|n| !n.is_empty())
        .map(|n| (n.as_str(), format!("{n}:")))
        .collect();

    let mut result = Vec::<(bool, String)>::new();
    let mut cur_lines = Vec::<&str>::new();
    let mut in_user = false;
    let mut in_bot = false;
    let mut bot_name = char_name.to_string();

    let flush_msg = |name: &str,
                     is_user_turn: bool,
                     lines_buf: &mut Vec<&str>,
                     out: &mut Vec<(bool, String)>| {
        let joined = lines_buf.join("\n");
        let needle = format!("{name}:");
        let mut parsed = joined.replacen(&needle, "", 1).trim().to_string();
        if append_names_for_group && is_group && !name.is_empty() {
            parsed = format!("{name}: {parsed}");
        }
        out.push((is_user_turn, parsed));
        lines_buf.clear();
    };

    for &line in lines.iter().skip(1) {
        if !user_name.is_empty() && line.starts_with(&user_prefix) {
            in_user = true;
            if in_bot {
                flush_msg(&bot_name, false, &mut cur_lines, &mut result);
            }
            in_bot = false;
        } else if (!char_name.is_empty() && line.starts_with(&char_prefix))
            || group_prefixes.iter().any(|(_, p)| line.starts_with(p))
        {
            if char_name.is_empty() || !line.starts_with(&char_prefix) {
                if let Some((matched_name, _)) =
                    group_prefixes.iter().find(|(_, p)| line.starts_with(p))
                {
                    bot_name = (*matched_name).to_string();
                }
            } else {
                bot_name = char_name.to_string();
            }
            in_bot = true;
            if in_user {
                flush_msg(user_name, true, &mut cur_lines, &mut result);
            }
            in_user = false;
        }
        cur_lines.push(line);
    }

    if in_user {
        flush_msg(user_name, true, &mut cur_lines, &mut result);
    } else if in_bot {
        flush_msg(&bot_name, false, &mut cur_lines, &mut result);
    }

    result
}

// =============================================================================
// ST Handlebars Story String Subset Evaluator
// =============================================================================

#[derive(Debug)]
struct TagMatch<'a> {
    start: usize,
    end: usize,
    trim_left: bool,
    trim_right: bool,
    inner: &'a str,
}

fn find_next_mustache(input: &str, from: usize) -> Option<TagMatch<'_>> {
    let slice = input.get(from..)?;
    let rel_open = slice.find("{{")?;
    let start = from + rel_open;
    let is_triple = input[start..].starts_with("{{{");
    let open_len = if is_triple { 3 } else { 2 };
    let close_delim = if is_triple { "}}}" } else { "}}" };
    let after_open = start + open_len;
    let rel_close = input[after_open..].find(close_delim)?;
    let raw_inner = &input[after_open..after_open + rel_close];
    let end = after_open + rel_close + close_delim.len();

    let (trim_left, rest) = if let Some(stripped) = raw_inner.strip_prefix('~') {
        (true, stripped)
    } else {
        (false, raw_inner)
    };
    let (trim_right, inner) = if let Some(stripped) = rest.strip_suffix('~') {
        (true, stripped)
    } else {
        (false, rest)
    };

    Some(TagMatch {
        start,
        end,
        trim_left,
        trim_right,
        inner: inner.trim(),
    })
}

fn eval_handlebars_subset(
    template: &str,
    params: &StoryStringParams<'_>,
    substitute: &dyn Fn(&str) -> String,
    depth: usize,
) -> String {
    if depth >= MAX_HANDLEBARS_DEPTH || !template.contains("{{") {
        return template.to_string();
    }

    let mut out = String::with_capacity(template.len());
    let mut cursor = 0usize;
    let mut trim_next_leading = false;

    while let Some(tag) = find_next_mustache(template, cursor) {
        let mut literal = &template[cursor..tag.start];
        if trim_next_leading {
            literal = literal.trim_start();
        }
        if tag.trim_left {
            literal = literal.trim_end();
        }
        out.push_str(literal);

        let block_open = tag
            .inner
            .strip_prefix("#if ")
            .or_else(|| tag.inner.strip_prefix("#if\t"))
            .map(|cond_var| (BlockKind::If, cond_var.trim()))
            .or_else(|| {
                tag.inner
                    .strip_prefix("#unless ")
                    .or_else(|| tag.inner.strip_prefix("#unless\t"))
                    .map(|cond_var| (BlockKind::Unless, cond_var.trim()))
            });

        if let Some((kind, var_name)) = block_open {
            if let Some(block) = find_matching_block(template, tag.end, kind) {
                let is_non_empty = params.lookup_known(var_name).is_some_and(|v| !v.is_empty());
                let take_then = match kind {
                    BlockKind::If => is_non_empty,
                    BlockKind::Unless => !is_non_empty,
                };
                let (mut branch, trim_start, trim_end) = if take_then {
                    (
                        block.then_slice,
                        tag.trim_right,
                        if block.else_slice.is_some() {
                            block.else_trim_left
                        } else {
                            block.close_trim_left
                        },
                    )
                } else if let Some(else_slice) = block.else_slice {
                    (else_slice, block.else_trim_right, block.close_trim_left)
                } else {
                    ("", false, false)
                };
                if trim_start {
                    branch = branch.trim_start();
                }
                if trim_end {
                    branch = branch.trim_end();
                }
                if !branch.is_empty() {
                    let branch_rendered =
                        eval_handlebars_subset(branch, params, substitute, depth + 1);
                    out.push_str(&branch_rendered);
                }
                cursor = block.after_close;
                trim_next_leading = block.close_trim_right;
                continue;
            }
        } else if tag.inner.eq_ignore_ascii_case("trim") {
            out.push_str("{{trim}}");
        } else if tag.inner.starts_with('!') || tag.inner.starts_with("//") {
            // Handlebars/ST comment tag: omit.
        } else if let Some(val) = params.lookup_known(tag.inner) {
            out.push_str(val);
        } else if tag.inner.contains("::") || tag.inner.contains(':') {
            // Preserve macro expressions like `{{outlet::foo}}`, `{{getvar::x}}`, `{{roll:1d6}}`
            // for downstream macro substitution.
            out.push_str("{{");
            out.push_str(tag.inner);
            out.push_str("}}");
        } else {
            // Try downstream macro engine (e.g. `{{date}}`, `{{model}}`); if unrecognized, clear
            // missing Handlebars variables to empty string just like Handlebars.compile.
            let raw_expr = format!("{{{{{}}}}}", tag.inner);
            let resolved = substitute(&raw_expr);
            if resolved != raw_expr {
                out.push_str(&resolved);
            }
        }

        cursor = tag.end;
        trim_next_leading = tag.trim_right;
    }

    let mut tail = &template[cursor..];
    if trim_next_leading {
        tail = tail.trim_start();
    }
    out.push_str(tail);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    If,
    Unless,
}

struct MatchedBlock<'a> {
    then_slice: &'a str,
    else_slice: Option<&'a str>,
    else_trim_left: bool,
    else_trim_right: bool,
    after_close: usize,
    close_trim_left: bool,
    close_trim_right: bool,
}

fn find_matching_block<'a>(
    template: &'a str,
    body_start: usize,
    outer_kind: BlockKind,
) -> Option<MatchedBlock<'a>> {
    let mut stack = vec![outer_kind];
    let mut cursor = body_start;
    let mut top_else: Option<(usize, usize, bool, bool)> = None;

    while let Some(tag) = find_next_mustache(template, cursor) {
        if tag.inner.starts_with("#if ") || tag.inner.starts_with("#if\t") {
            stack.push(BlockKind::If);
        } else if tag.inner.starts_with("#unless ") || tag.inner.starts_with("#unless\t") {
            stack.push(BlockKind::Unless);
        } else if tag.inner == "else" {
            if stack.len() == 1 && top_else.is_none() {
                top_else = Some((tag.start, tag.end, tag.trim_left, tag.trim_right));
            }
        } else if tag.inner == "/if" || tag.inner == "/unless" {
            let expected = if tag.inner == "/if" {
                BlockKind::If
            } else {
                BlockKind::Unless
            };
            if stack.last().copied() != Some(expected) {
                return None;
            }
            stack.pop();
            if stack.is_empty() {
                let (then_slice, else_slice, else_trim_left, else_trim_right) = match top_else {
                    Some((else_start, else_end, trim_left, trim_right)) => (
                        &template[body_start..else_start],
                        Some(&template[else_end..tag.start]),
                        trim_left,
                        trim_right,
                    ),
                    None => (&template[body_start..tag.start], None, false, false),
                };
                return Some(MatchedBlock {
                    then_slice,
                    else_slice,
                    else_trim_left,
                    else_trim_right,
                    after_close: tag.end,
                    close_trim_left: tag.trim_left,
                    close_trim_right: tag.trim_right,
                });
            }
        }
        cursor = tag.end;
    }

    None
}

/// Groups activated WorldInfo depth entries (`position == 4`) by `(depth, role)` into in-chat extension prompts.
pub fn group_world_info_depth_prompts(
    entries: &[(usize, u8, String)],
) -> Vec<TextCompletionExtensionPrompt> {
    let mut grouped = BTreeMap::<(usize, u8), Vec<String>>::new();
    for (depth, role, content) in entries {
        if content.trim().is_empty() {
            continue;
        }
        grouped
            .entry((*depth, *role))
            .or_default()
            .push(content.clone());
    }
    grouped
        .into_iter()
        .map(|((depth, role), items)| TextCompletionExtensionPrompt {
            identifier: format!("custom_wi_depth_{depth}_role_{role}"),
            value: items.join("\n"),
            position: EXTENSION_PROMPT_IN_CHAT,
            depth,
            role,
            scan: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop_sub(s: &str) -> String {
        s.to_string()
    }

    fn simple_word_tokens(s: &str) -> usize {
        if s.is_empty() {
            0
        } else {
            s.split_whitespace().count().max(1)
        }
    }

    fn msg(role: TextCompletionRole, name: &str, text: &str) -> TextCompletionMessage {
        TextCompletionMessage {
            role,
            name: name.to_string(),
            text: text.to_string(),
            is_user: role == TextCompletionRole::User,
            is_system: role == TextCompletionRole::System,
            is_example: false,
            force_avatar: false,
            original_index: None,
        }
    }

    // -------------------------------------------------------------------------
    // 1. Story String Handlebars tests
    // -------------------------------------------------------------------------

    #[test]
    fn story_string_handles_if_else_trim_and_missing_vars() {
        let story_cfg = StoryStringConfig {
            story_string: "{{#if system}}{{system}}\n{{/if}}\
{{#if wiBefore}}{{wiBefore}}\n{{/if}}\
{{#if description}}Desc: {{description}}\n{{else}}No desc\n{{/if}}\
{{#if personality}}Pers: {{personality}}\n{{#if missingNested}}NOPE {{unknownLeaf}}\n{{/if}}{{else}}Default Pers\n{{/if}}\
{{#if scenario}}Scene: {{scenario}}\n{{/if}}\
{{trim}}\n\
{{#if persona}}Persona: {{persona}}\n{{/if}}\
{{#if wiAfter}}{{wiAfter}}\n{{/if}}\
Unknown: {{doesNotExist}}".to_string(),
            ..Default::default()
        };
        let instruct = InstructModeConfig::default();
        let params = StoryStringParams {
            system: "Sys prompt",
            wi_before: "Lore before",
            wi_after: "Lore after",
            description: "Brave knight",
            personality: "",
            scenario: "Dark forest",
            persona: "Traveler",
            char_name: "Alice",
            user_name: "Bob",
            ..Default::default()
        };

        let out = render_story_string(&params, &story_cfg, &instruct, &noop_sub);
        assert_eq!(
            out,
            "Sys prompt\nLore before\nDesc: Brave knight\nDefault Pers\nScene: Dark forestPersona: Traveler\nLore after\nUnknown: \n"
        );
    }

    #[test]
    fn story_string_nested_if_with_present_outer_and_missing_inner() {
        let story_cfg = StoryStringConfig {
            story_string: "{{#if description}}[{{char}}: {{description}}{{#if personality}} | {{personality}}{{/if}}{{#if unknownVar}} | {{unknownVar}}{{/if}}]{{/if}}".to_string(),
            ..Default::default()
        };
        let params = StoryStringParams {
            description: "Mage",
            personality: "Calm",
            char_name: "Rin",
            user_name: "Shirou",
            ..Default::default()
        };
        let out = render_story_string(
            &params,
            &story_cfg,
            &InstructModeConfig::default(),
            &noop_sub,
        );
        assert_eq!(out, "[Rin: Mage | Calm]\n");
    }

    // -------------------------------------------------------------------------
    // 2. Instruct Mode tests
    // -------------------------------------------------------------------------

    #[test]
    fn instruct_mode_formats_first_last_wrap_system_same_as_user_and_alignment() {
        let instruct = InstructModeConfig {
            enabled: true,
            input_sequence: "<|user|>".to_string(),
            input_suffix: "<|end|>\n".to_string(),
            output_sequence: "<|assistant|>".to_string(),
            output_suffix: "<|end|>\n".to_string(),
            system_sequence: "<|system|>".to_string(),
            system_suffix: "<|sys_end|>\n".to_string(),
            first_input_sequence: "<|first_user|>".to_string(),
            first_output_sequence: "<|first_assistant|>".to_string(),
            last_input_sequence: "<|last_user|>".to_string(),
            last_output_sequence: "<|last_assistant|>".to_string(),
            story_string_prefix: "<|bos|><|system|>".to_string(),
            story_string_suffix: "<|end|>\n".to_string(),
            user_alignment_message: "Begin roleplay.".to_string(),
            wrap: true,
            macro_replace: true,
            names_behavior: NAMES_BEHAVIOR_ALWAYS,
            system_same_as_user: true,
            sequences_as_stop_strings: true,
            ..Default::default()
        };

        // Test system_same_as_user on narrator message
        let narrator = msg(TextCompletionRole::System, "", "Narration");
        let narrator_fmt = format_instruct_message(
            &narrator,
            &instruct,
            false,
            "Bob",
            "Alice",
            InstructSequenceOverride::None,
            &noop_sub,
        );
        assert_eq!(narrator_fmt, "<|user|>\nNarration<|end|>\n");

        // Test full assembly: first message is assistant (so user_alignment_message triggers!),
        // followed by user message (gets last_input_sequence), then tail gets last_output_sequence.
        let input = AssembleTextCompletionInput {
            story_config: StoryStringConfig {
                story_string: "{{#if system}}{{system}}{{/if}}".to_string(),
                chat_start: String::new(),
                ..Default::default()
            },
            instruct,
            system_prompt: "You are Alice.".to_string(),
            user_name: "Bob".to_string(),
            char_name: "Alice".to_string(),
            max_context: 4096,
            max_response: 512,
            token_padding: 0,
            history: vec![
                msg(TextCompletionRole::Assistant, "Alice", "Hello!"),
                msg(TextCompletionRole::User, "Bob", "Hi Alice."),
            ],
            ..Default::default()
        };

        let res = assemble_text_completion_prompt(&input, &noop_sub, &simple_word_tokens);
        assert!(
            res.prompt
                .starts_with("<|bos|><|system|>\nYou are Alice.<|end|>\n")
        );
        assert!(
            res.prompt
                .contains("<|first_user|>\nBob: Begin roleplay.<|end|>\n")
        );
        assert!(
            res.prompt
                .contains("<|first_assistant|>\nAlice: Hello!<|end|>\n")
        );
        assert!(res.prompt.contains("<|last_user|>\nBob: Hi Alice.<|end|>"));
        assert!(res.prompt.ends_with("\n<|last_assistant|>\nAlice:"));
        assert!(res.stop_strings.contains(&"\n<|user|>".to_string()));
        assert!(res.stop_strings.contains(&"\n<|assistant|>".to_string()));
        assert!(
            res.stop_strings
                .contains(&"\n<|first_assistant|>".to_string())
        );
        assert!(
            res.stop_strings
                .contains(&"\n<|last_assistant|>".to_string())
        );
    }

    #[test]
    fn instruct_mode_names_behavior_force_only_prefixes_groups_or_force_avatar() {
        let instruct = InstructModeConfig {
            enabled: true,
            input_sequence: "### Input:".to_string(),
            output_sequence: "### Output:".to_string(),
            wrap: false,
            names_behavior: NAMES_BEHAVIOR_FORCE,
            ..Default::default()
        };
        let char_msg = msg(TextCompletionRole::Assistant, "Alice", "Hi");
        let solo = format_instruct_message(
            &char_msg,
            &instruct,
            false,
            "Bob",
            "Alice",
            InstructSequenceOverride::None,
            &noop_sub,
        );
        assert_eq!(solo, "### Output:Hi");

        let group = format_instruct_message(
            &char_msg,
            &instruct,
            true,
            "Bob",
            "Alice",
            InstructSequenceOverride::None,
            &noop_sub,
        );
        assert_eq!(group, "### Output:Alice: Hi");
    }

    // -------------------------------------------------------------------------
    // 3. Non-Instruct plain text continuation tests
    // -------------------------------------------------------------------------

    #[test]
    fn non_instruct_plain_text_mode_with_chat_start_examples_force_name2_and_stops() {
        let input = AssembleTextCompletionInput {
            story_config: StoryStringConfig {
                story_string: "{{#if description}}{{description}}\n{{/if}}".to_string(),
                chat_start: "***".to_string(),
                example_separator: "---".to_string(),
                always_force_name2: true,
                names_as_stop_strings: true,
                use_stop_strings: true,
                ..Default::default()
            },
            instruct: InstructModeConfig {
                enabled: false,
                ..Default::default()
            },
            description: "Alice is a detective.".to_string(),
            character_mes_examples: "<START>\nBob: Clue?\nAlice: Found one.".to_string(),
            user_name: "Bob".to_string(),
            char_name: "Alice".to_string(),
            max_context: 4096,
            max_response: 512,
            token_padding: 0,
            history: vec![msg(TextCompletionRole::User, "Bob", "What now?")],
            ..Default::default()
        };

        let res = assemble_text_completion_prompt(&input, &noop_sub, &simple_word_tokens);
        assert_eq!(
            res.prompt,
            "Alice is a detective.\n---\nBob: Clue?\nAlice: Found one.\n***\nBob: What now?\nAlice:"
        );
        assert!(res.stop_strings.contains(&"\nBob:".to_string()));
        assert!(res.stop_strings.contains(&"\n***".to_string()));
        assert!(res.stop_strings.contains(&"\n---".to_string()));
        assert_eq!(res.history_message_count, 1);
    }

    // -------------------------------------------------------------------------
    // 4. Generation modes: normal / continue / impersonate / quiet / swipe + prompt_bias
    // -------------------------------------------------------------------------

    #[test]
    fn generation_modes_continue_impersonate_quiet_swipe_and_prompt_bias() {
        let base_history = vec![
            msg(TextCompletionRole::User, "Bob", "Hello"),
            msg(TextCompletionRole::Assistant, "Alice", "Welcome back"),
        ];

        // Continue mode: does NOT add trailing newline or new name prefix after continued text
        let cont = assemble_text_completion_prompt(
            &AssembleTextCompletionInput {
                story_config: StoryStringConfig {
                    story_string: String::new(),
                    chat_start: String::new(),
                    always_force_name2: true,
                    ..Default::default()
                },
                user_name: "Bob".to_string(),
                char_name: "Alice".to_string(),
                generation_type: TextCompletionGenerationType::Continue,
                max_context: 4096,
                max_response: 256,
                token_padding: 0,
                history: base_history.clone(),
                ..Default::default()
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert_eq!(cont.prompt, "Bob: Hello\nAlice: Welcome back");

        // Impersonate mode: ends with `Bob:` and stops on `\nAlice:`
        let imp = assemble_text_completion_prompt(
            &AssembleTextCompletionInput {
                story_config: StoryStringConfig {
                    story_string: String::new(),
                    chat_start: String::new(),
                    always_force_name2: true,
                    names_as_stop_strings: true,
                    ..Default::default()
                },
                user_name: "Bob".to_string(),
                char_name: "Alice".to_string(),
                generation_type: TextCompletionGenerationType::Impersonate,
                max_context: 4096,
                max_response: 256,
                token_padding: 0,
                history: base_history.clone(),
                ..Default::default()
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert_eq!(imp.prompt, "Bob: Hello\nAlice: Welcome back\nBob:");
        assert_eq!(
            imp.stop_strings.first().map(String::as_str),
            Some("\nAlice:")
        );

        // Quiet mode: appends quiet prompt at depth 0
        let quiet = assemble_text_completion_prompt(
            &AssembleTextCompletionInput {
                story_config: StoryStringConfig {
                    story_string: String::new(),
                    chat_start: String::new(),
                    ..Default::default()
                },
                user_name: "Bob".to_string(),
                char_name: "Alice".to_string(),
                generation_type: TextCompletionGenerationType::Quiet,
                quiet_prompt: Some("Summarize the scene.".to_string()),
                quiet_to_loud: false,
                max_context: 4096,
                max_response: 256,
                token_padding: 0,
                history: base_history.clone(),
                ..Default::default()
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert_eq!(
            quiet.prompt,
            "Bob: Hello\nAlice: Welcome back\nSummarize the scene."
        );

        // Swipe mode + prompt_bias: drops last assistant message and appends `Alice: Sure,`
        let swipe = assemble_text_completion_prompt(
            &AssembleTextCompletionInput {
                story_config: StoryStringConfig {
                    story_string: String::new(),
                    chat_start: String::new(),
                    always_force_name2: true,
                    ..Default::default()
                },
                user_name: "Bob".to_string(),
                char_name: "Alice".to_string(),
                generation_type: TextCompletionGenerationType::Swipe,
                prompt_bias: "Sure,".to_string(),
                max_context: 4096,
                max_response: 256,
                token_padding: 0,
                history: base_history,
                ..Default::default()
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert_eq!(swipe.prompt, "Bob: Hello\nAlice: Sure,");
        assert_eq!(swipe.history_message_count, 1);
    }

    // -------------------------------------------------------------------------
    // 5. In-chat extension_prompts & WorldInfo depth injection order
    // -------------------------------------------------------------------------

    #[test]
    fn in_chat_extensions_and_world_info_depth_inject_in_exact_order() {
        let mut wi_exts = group_world_info_depth_prompts(&[
            (1, EXTENSION_ROLE_SYSTEM, "WI depth 1 lore".to_string()),
            (0, EXTENSION_ROLE_ASSISTANT, "WI depth 0 asst".to_string()),
        ]);
        wi_exts.push(TextCompletionExtensionPrompt {
            identifier: "2_floating_prompt".to_string(),
            value: "[Author's Note]".to_string(),
            position: EXTENSION_PROMPT_IN_CHAT,
            depth: 1,
            role: EXTENSION_ROLE_SYSTEM,
            scan: false,
        });

        let input = AssembleTextCompletionInput {
            story_config: StoryStringConfig {
                story_string: String::new(),
                chat_start: String::new(),
                ..Default::default()
            },
            user_name: "Bob".to_string(),
            char_name: "Alice".to_string(),
            max_context: 4096,
            max_response: 256,
            token_padding: 0,
            history: vec![
                msg(TextCompletionRole::User, "Bob", "Msg 0"),
                msg(TextCompletionRole::Assistant, "Alice", "Msg 1"),
                msg(TextCompletionRole::User, "Bob", "Msg 2"),
            ],
            extension_prompts: wi_exts,
            ..Default::default()
        };

        let res = assemble_text_completion_prompt(&input, &noop_sub, &simple_word_tokens);
        // At depth 1 (before Msg 2): `2_floating_prompt` sorts before `custom_wi_depth_1_role_0`.
        // At depth 0 (after Msg 2): `custom_wi_depth_0_role_2` (Assistant -> `Alice: WI depth 0 asst`).
        assert_eq!(
            res.prompt,
            "Bob: Msg 0\nAlice: Msg 1\n[Author's Note]\nWI depth 1 lore\nBob: Msg 2\nAlice: WI depth 0 asst"
        );
    }

    // -------------------------------------------------------------------------
    // 6. Token budget truncation + example filling + CFG budget deduction
    // -------------------------------------------------------------------------

    #[test]
    fn token_budget_truncates_old_history_fills_examples_and_deducts_cfg_overhead() {
        // Each message is ~5 words; negative CFG prompt is 6 words -> deducts 6 tokens!
        // max_context=30, max_response=10 => base_budget=20, cfg_overhead=6 => max_prompt_tokens=14.
        let input = AssembleTextCompletionInput {
            story_config: StoryStringConfig {
                story_string: "Hero story".to_string(), // 2 tokens
                chat_start: String::new(),
                example_separator: String::new(),
                pin_examples: false,
                ..Default::default()
            },
            cfg: Some(CfgPromptConfig {
                guidance_scale: 1.5,
                positive_prompt: Some("vivid detail".to_string()), // 2 tokens
                negative_prompt: Some("bad boring dull flat weak slow".to_string()), // 6 tokens
                insertion_depth: 1,
                separator: "\n".to_string(),
                combine_mode: CfgCombineMode::Replace,
            }),
            character_mes_examples: "<START>\nBob: ex1\nAlice: ex2\n<START>\nBob: huge example one two three four five six seven eight".to_string(),
            user_name: "Bob".to_string(),
            char_name: "Alice".to_string(),
            max_context: 30,
            max_response: 10,
            token_padding: 0,
            history: vec![
                msg(TextCompletionRole::User, "Bob", "oldest one two three four"),
                msg(TextCompletionRole::Assistant, "Alice", "middle one two three four"),
                msg(TextCompletionRole::User, "Bob", "newest msg"),
            ],
            ..Default::default()
        };

        let res = assemble_text_completion_prompt(&input, &noop_sub, &simple_word_tokens);
        assert_eq!(res.cfg_overhead_tokens, 6);
        assert_eq!(res.max_prompt_tokens, 14);
        assert!(
            res.prompt.contains("newest msg"),
            "newest message must survive"
        );
        assert!(
            !res.prompt.contains("oldest one two three four"),
            "oldest message must be truncated under CFG-reduced budget"
        );
        assert!(
            res.positive_prompt
                .as_deref()
                .unwrap()
                .contains("vivid detail")
        );
        assert!(
            res.negative_prompt
                .as_deref()
                .unwrap()
                .contains("bad boring dull flat weak slow")
        );
        assert_eq!(res.cfg_guidance_scale, Some(1.5));
        assert!(
            res.included_examples_count <= 1,
            "second huge example should not fit"
        );
    }

    #[test]
    fn names_behavior_deserializes_both_strings_and_integers() {
        let from_str: InstructModeConfig =
            serde_json::from_str(r#"{"names_behavior":"always","macro":false}"#).unwrap();
        assert_eq!(from_str.names_behavior, NAMES_BEHAVIOR_ALWAYS);
        assert!(!from_str.macro_replace);

        let from_int: InstructModeConfig =
            serde_json::from_str(r#"{"names_behavior":0,"names_force_groups":true}"#).unwrap();
        assert_eq!(from_int.names_behavior, NAMES_BEHAVIOR_NONE);
        assert_eq!(from_int.effective_names_behavior(), NAMES_BEHAVIOR_FORCE);
    }

    #[test]
    fn story_string_in_chat_position_injects_at_depth_without_story_prefix() {
        let input = AssembleTextCompletionInput {
            story_config: StoryStringConfig {
                story_string: "World: {{description}}".to_string(),
                story_string_position: EXTENSION_PROMPT_IN_CHAT,
                story_string_depth: 1,
                story_string_role: EXTENSION_ROLE_SYSTEM,
                chat_start: String::new(),
                ..Default::default()
            },
            instruct: InstructModeConfig {
                enabled: true,
                story_string_prefix: "<|SYS|>".to_string(),
                story_string_suffix: "</|SYS|>".to_string(),
                system_sequence: "<|sys|>".to_string(),
                system_suffix: "</|sys|>\n".to_string(),
                input_sequence: "<|u|>".to_string(),
                input_suffix: "</|u|>\n".to_string(),
                output_sequence: "<|a|>".to_string(),
                output_suffix: "</|a|>\n".to_string(),
                wrap: false,
                ..Default::default()
            },
            description: "Cyberpunk city".to_string(),
            user_name: "Bob".to_string(),
            char_name: "Alice".to_string(),
            max_context: 4096,
            max_response: 256,
            token_padding: 0,
            history: vec![
                msg(TextCompletionRole::User, "Bob", "Turn 1"),
                msg(TextCompletionRole::Assistant, "Alice", "Turn 2"),
                msg(TextCompletionRole::User, "Bob", "Turn 3"),
            ],
            ..Default::default()
        };

        let res = assemble_text_completion_prompt(&input, &noop_sub, &simple_word_tokens);
        // Should NOT apply story_string_prefix/suffix when IN_CHAT
        assert!(!res.prompt.contains("<|SYS|>"));
        assert!(!res.prompt.contains("</|SYS|>"));
        // Should be injected at depth 1 (between Turn 2 and Turn 3) wrapped with system_sequence
        let pos_turn2 = res.prompt.find("Turn 2").unwrap();
        let pos_story = res
            .prompt
            .find("<|sys|>World: Cyberpunk city</|sys|>")
            .unwrap();
        let pos_turn3 = res.prompt.find("Turn 3").unwrap();
        assert!(pos_turn2 < pos_story && pos_story < pos_turn3);
    }

    #[test]
    fn instruct_examples_and_skip_examples_and_empty_chat() {
        let instruct = InstructModeConfig {
            enabled: true,
            input_sequence: "<|user|>".to_string(),
            input_suffix: "<|end|>\n".to_string(),
            output_sequence: "<|asst|>".to_string(),
            output_suffix: "<|end|>\n".to_string(),
            wrap: false,
            names_behavior: NAMES_BEHAVIOR_NONE,
            skip_examples: false,
            ..Default::default()
        };

        let formatted = assemble_text_completion_prompt(
            &AssembleTextCompletionInput {
                story_config: StoryStringConfig {
                    story_string: "Intro\n".to_string(),
                    example_separator: "***".to_string(),
                    chat_start: "===CHAT===".to_string(),
                    single_line: true,
                    ..Default::default()
                },
                instruct: instruct.clone(),
                character_mes_examples: "<START>\nBob: Hey\nAlice: Hello!".to_string(),
                user_name: "Bob".to_string(),
                char_name: "Alice".to_string(),
                is_group: true,
                group_member_names: vec!["Alice".to_string(), "Carol".to_string()],
                max_context: 4096,
                max_response: 256,
                token_padding: 0,
                history: vec![],
                ..Default::default()
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert!(formatted.prompt.contains("<|user|>Hey<|end|>\n"));
        assert!(formatted.prompt.contains("<|asst|>Hello!<|end|>\n"));
        assert!(formatted.prompt.contains("===CHAT===\n"));
        assert_eq!(formatted.history_message_count, 0);
        assert_eq!(
            formatted.stop_strings.first().map(String::as_str),
            Some("\n")
        );
        assert!(formatted.stop_strings.contains(&"\nCarol:".to_string()));

        // Now with skip_examples = true
        let mut skipped_instruct = instruct;
        skipped_instruct.skip_examples = true;
        let skipped = assemble_text_completion_prompt(
            &AssembleTextCompletionInput {
                story_config: StoryStringConfig {
                    story_string: String::new(),
                    example_separator: "***".to_string(),
                    chat_start: String::new(),
                    ..Default::default()
                },
                instruct: skipped_instruct,
                character_mes_examples: "<START>\nBob: Hey\nAlice: Hello!".to_string(),
                user_name: "Bob".to_string(),
                char_name: "Alice".to_string(),
                max_context: 4096,
                max_response: 256,
                token_padding: 0,
                history: vec![],
                ..Default::default()
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert!(skipped.prompt.contains("***\nBob: Hey\nAlice: Hello!\n"));
    }

    #[test]
    fn story_string_if_nesting_unless_with_inner_and_outer_else_all_combinations() {
        let story_cfg = StoryStringConfig {
            story_string:
                "{{#if description}}{{#unless personality}}A{{else}}B{{/unless}}{{else}}C{{/if}}"
                    .to_string(),
            ..Default::default()
        };
        let instruct = InstructModeConfig::default();

        let cases = [
            ("desc", "", "A\n"),
            ("desc", "pers", "B\n"),
            ("", "", "C\n"),
            ("", "pers", "C\n"),
        ];
        for (description, personality, expected) in cases {
            let params = StoryStringParams {
                description,
                personality,
                ..Default::default()
            };
            let out = render_story_string(&params, &story_cfg, &instruct, &noop_sub);
            assert_eq!(
                out, expected,
                "failed for description={description:?}, personality={personality:?}"
            );
        }
    }

    #[test]
    fn story_string_unless_nesting_if_with_inner_and_outer_else_all_combinations() {
        let story_cfg = StoryStringConfig {
            story_string:
                "{{#unless description}}{{#if personality}}A{{else}}B{{/if}}{{else}}C{{/unless}}"
                    .to_string(),
            ..Default::default()
        };
        let instruct = InstructModeConfig::default();

        let cases = [
            ("", "pers", "A\n"),
            ("", "", "B\n"),
            ("desc", "pers", "C\n"),
            ("desc", "", "C\n"),
        ];
        for (description, personality, expected) in cases {
            let params = StoryStringParams {
                description,
                personality,
                ..Default::default()
            };
            let out = render_story_string(&params, &story_cfg, &instruct, &noop_sub);
            assert_eq!(
                out, expected,
                "failed for description={description:?}, personality={personality:?}"
            );
        }
    }

    #[test]
    fn story_string_three_level_mixed_nesting_and_mismatched_tags() {
        let story_cfg = StoryStringConfig {
            story_string: "{{#if system}}{{#unless description}}{{#if personality}}L3-T{{else}}L3-F{{/if}}{{else}}L2-E{{/unless}}{{else}}L1-E{{/if}}".to_string(),
            ..Default::default()
        };
        let instruct = InstructModeConfig::default();

        let cases = [
            ("sys", "", "pers", "L3-T\n"),
            ("sys", "", "", "L3-F\n"),
            ("sys", "desc", "pers", "L2-E\n"),
            ("sys", "desc", "", "L2-E\n"),
            ("", "", "pers", "L1-E\n"),
            ("", "desc", "", "L1-E\n"),
        ];
        for (system, description, personality, expected) in cases {
            let params = StoryStringParams {
                system,
                description,
                personality,
                ..Default::default()
            };
            let out = render_story_string(&params, &story_cfg, &instruct, &noop_sub);
            assert_eq!(
                out, expected,
                "failed for system={system:?}, description={description:?}, personality={personality:?}"
            );
        }

        // Mismatched nested closing tags must not panic or steal unrelated blocks.
        let malformed = StoryStringConfig {
            story_string:
                "pre{{#if description}}{{#unless personality}}inner{{/if}}{{/unless}}post"
                    .to_string(),
            ..Default::default()
        };
        let params = StoryStringParams {
            description: "desc",
            personality: "",
            ..Default::default()
        };
        let out = render_story_string(&params, &malformed, &instruct, &noop_sub);
        assert!(out.starts_with("pre"));
        assert!(out.ends_with("post\n"));
    }

    #[test]
    fn story_string_else_whitespace_control_boundaries() {
        let instruct = InstructModeConfig::default();

        // 1. Symmetric `{{~#if ...~}}...{{~else~}}...{{~/if~}}`
        let sym_cfg = StoryStringConfig {
            story_string:
                "HEAD  {{~#if description~}}\n  THEN  \n{{~else~}}\n  ELSE  \n{{~/if~}}  TAIL"
                    .to_string(),
            ..Default::default()
        };
        let t_out = render_story_string(
            &StoryStringParams {
                description: "present",
                ..Default::default()
            },
            &sym_cfg,
            &instruct,
            &noop_sub,
        );
        assert_eq!(t_out, "HEADTHENTAIL\n");
        let f_out = render_story_string(
            &StoryStringParams::default(),
            &sym_cfg,
            &instruct,
            &noop_sub,
        );
        assert_eq!(f_out, "HEADELSETAIL\n");

        // 2. `then` branch end is governed by `else_trim_left` (false), NOT `close_trim_left` (true).
        let close_only_cfg = StoryStringConfig {
            story_string: "[{{#if description}}  THEN  {{else}}  ELSE  {{~/if}}]".to_string(),
            ..Default::default()
        };
        assert_eq!(
            render_story_string(
                &StoryStringParams {
                    description: "ok",
                    ..Default::default()
                },
                &close_only_cfg,
                &instruct,
                &noop_sub,
            ),
            "[  THEN  ]\n"
        );
        assert_eq!(
            render_story_string(
                &StoryStringParams::default(),
                &close_only_cfg,
                &instruct,
                &noop_sub,
            ),
            "[  ELSE]\n"
        );

        // 3. `else` branch start is governed by `else_trim_right` (false), NOT `open.trim_right` (true).
        let open_only_cfg = StoryStringConfig {
            story_string: "[{{#if description~}}  THEN  {{else}}  ELSE  {{/if}}]".to_string(),
            ..Default::default()
        };
        assert_eq!(
            render_story_string(
                &StoryStringParams {
                    description: "ok",
                    ..Default::default()
                },
                &open_only_cfg,
                &instruct,
                &noop_sub,
            ),
            "[THEN  ]\n"
        );
        assert_eq!(
            render_story_string(
                &StoryStringParams::default(),
                &open_only_cfg,
                &instruct,
                &noop_sub,
            ),
            "[  ELSE  ]\n"
        );

        // 4. `{{~else~}}` trims end of `then` and start of `else` without touching outer edges.
        let else_only_cfg = StoryStringConfig {
            story_string: "[{{#if description}}  THEN  {{~else~}}  ELSE  {{/if}}]".to_string(),
            ..Default::default()
        };
        assert_eq!(
            render_story_string(
                &StoryStringParams {
                    description: "ok",
                    ..Default::default()
                },
                &else_only_cfg,
                &instruct,
                &noop_sub,
            ),
            "[  THEN]\n"
        );
        assert_eq!(
            render_story_string(
                &StoryStringParams::default(),
                &else_only_cfg,
                &instruct,
                &noop_sub,
            ),
            "[ELSE  ]\n"
        );

        // 5. Same whitespace control semantics for `#unless`.
        let unless_cfg = StoryStringConfig {
            story_string: "A  {{~#unless description~}}  EMPTY  {{~else~}}  FULL  {{~/unless~}}  B"
                .to_string(),
            ..Default::default()
        };
        assert_eq!(
            render_story_string(
                &StoryStringParams::default(),
                &unless_cfg,
                &instruct,
                &noop_sub,
            ),
            "AEMPTYB\n"
        );
        assert_eq!(
            render_story_string(
                &StoryStringParams {
                    description: "present",
                    ..Default::default()
                },
                &unless_cfg,
                &instruct,
                &noop_sub,
            ),
            "AFULLB\n"
        );
    }

    #[test]
    fn assemble_with_overrides_caps_examples_and_history_and_continue_tail() {
        let base_input = AssembleTextCompletionInput {
            story_config: StoryStringConfig {
                story_string: "Intro.\n".to_string(),
                chat_start: String::new(),
                example_separator: String::new(),
                pin_examples: false,
                ..Default::default()
            },
            character_mes_examples: "<START>\nBob: ex1\nAlice: a1\n<START>\nBob: ex2\nAlice: a2"
                .to_string(),
            user_name: "Bob".to_string(),
            char_name: "Alice".to_string(),
            max_context: 4096,
            max_response: 256,
            token_padding: 0,
            history: vec![
                msg(TextCompletionRole::User, "Bob", "turn0"),
                msg(TextCompletionRole::Assistant, "Alice", "turn1"),
                msg(TextCompletionRole::User, "Bob", "turn2"),
            ],
            ..Default::default()
        };

        let capped_ex = assemble_text_completion_prompt_with_overrides(
            &base_input,
            TextCompletionAssemblyOverrides {
                max_examples: Some(1),
                max_history_messages: None,
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert_eq!(capped_ex.included_examples_count, 1);
        assert!(capped_ex.prompt.contains("ex1"));
        assert!(!capped_ex.prompt.contains("ex2"));
        assert_eq!(capped_ex.history_message_count, 3);

        let capped_hist = assemble_text_completion_prompt_with_overrides(
            &base_input,
            TextCompletionAssemblyOverrides {
                max_examples: Some(0),
                max_history_messages: Some(1),
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert_eq!(capped_hist.included_examples_count, 0);
        assert_eq!(capped_hist.history_message_count, 1);
        assert!(!capped_hist.prompt.contains("turn0"));
        assert!(!capped_hist.prompt.contains("turn1"));
        assert!(capped_hist.prompt.contains("turn2"));

        // Continue mode keeps the continued tail when capped to 1, and drops it when capped to 0.
        let mut cont_input = base_input;
        cont_input.generation_type = TextCompletionGenerationType::Continue;
        cont_input.history = vec![
            msg(TextCompletionRole::User, "Bob", "older"),
            msg(TextCompletionRole::Assistant, "Alice", "continuing tail"),
        ];

        let cont_one = assemble_text_completion_prompt_with_overrides(
            &cont_input,
            TextCompletionAssemblyOverrides {
                max_examples: Some(0),
                max_history_messages: Some(1),
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert_eq!(cont_one.history_message_count, 1);
        assert!(!cont_one.prompt.contains("older"));
        assert!(cont_one.prompt.ends_with("Alice: continuing tail"));

        let cont_zero = assemble_text_completion_prompt_with_overrides(
            &cont_input,
            TextCompletionAssemblyOverrides {
                max_examples: Some(0),
                max_history_messages: Some(0),
            },
            &noop_sub,
            &simple_word_tokens,
        );
        assert_eq!(cont_zero.history_message_count, 0);
        assert!(!cont_zero.prompt.contains("older"));
        assert!(!cont_zero.prompt.contains("continuing tail"));
    }
}
