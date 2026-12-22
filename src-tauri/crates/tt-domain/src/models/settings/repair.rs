use std::fmt;

use serde_json::value::{RawValue, to_raw_value};

use crate::json_document::JsonDocument;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UserSettingsRepairReport {
    null_prompts: usize,
    null_prompt_order_lists: usize,
    null_prompt_order_references: usize,
    normalized_main_api: bool,
}

impl UserSettingsRepairReport {
    pub fn changed(&self) -> bool {
        self.null_prompts > 0
            || self.null_prompt_order_lists > 0
            || self.null_prompt_order_references > 0
            || self.normalized_main_api
    }
}

impl fmt::Display for UserSettingsRepairReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "removed {} null prompt entries, {} null prompt_order entries, {} null prompt_order.order entries",
            self.null_prompts, self.null_prompt_order_lists, self.null_prompt_order_references
        )?;
        if self.normalized_main_api {
            write!(
                formatter,
                ", normalized main_api to \"{CANONICAL_MAIN_API}\""
            )?;
        }
        Ok(())
    }
}

/// The settings objects holding PromptManager lists: the settings root and this member of it.
const PROMPT_MANAGER_SETTINGS: &str = "oai_settings";
const PROMPTS: &str = "prompts";
const PROMPT_ORDER: &str = "prompt_order";
const ORDER: &str = "order";
const MAIN_API: &str = "main_api";
const CANONICAL_MAIN_API: &str = "openai";

/// Entries are compared and kept as text, so a prompt is never decoded;
/// a member that is not a list stays as it is.
///
/// If a top-level `main_api` field is present with any value other than `"openai"`
/// (e.g. legacy Text Completion APIs such as `"textgenerationwebui"`, `"kobold"`,
/// `"koboldhorde"`, `"novel"`, `"poe"`), it is silently normalized to `"openai"`
/// while preserving all other legacy settings fields verbatim.
pub fn repair_prompt_manager_settings(settings: &mut JsonDocument) -> UserSettingsRepairReport {
    let mut report = UserSettingsRepairReport::default();
    repair_main_api(settings, &mut report);
    repair_prompt_lists(settings, &mut report);
    if let Ok(Some(prompt_manager)) = settings.object_mut(&[PROMPT_MANAGER_SETTINGS]) {
        repair_prompt_lists(prompt_manager, &mut report);
    }
    report
}

fn repair_main_api(settings: &mut JsonDocument, report: &mut UserSettingsRepairReport) {
    let Some(raw) = settings.get_raw(MAIN_API) else {
        return;
    };
    if raw.get() == "\"openai\"" {
        return;
    }
    if let Ok(value) = serde_json::from_str::<String>(raw.get())
        && value == CANONICAL_MAIN_API
    {
        return;
    }
    settings.set(
        MAIN_API,
        to_raw_value(CANONICAL_MAIN_API).expect("canonical main_api serializes"),
    );
    report.normalized_main_api = true;
}

fn repair_prompt_lists(settings: &mut JsonDocument, report: &mut UserSettingsRepairReport) {
    if let Some(raw) = raw_field(settings, PROMPTS)
        && raw.get().contains("null")
        && let Ok(mut prompts) = serde_json::from_str::<Vec<Box<RawValue>>>(raw.get())
    {
        let removed = remove_nulls(&mut prompts);
        if removed > 0 {
            report.null_prompts += removed;
            set_list(settings, PROMPTS, &prompts);
        }
    }

    let Some(raw) = raw_field(settings, PROMPT_ORDER) else {
        return;
    };
    if !raw.get().contains("null") {
        return;
    }
    let Ok(mut prompt_order) = serde_json::from_str::<Vec<Box<RawValue>>>(raw.get()) else {
        return;
    };
    let removed_lists = remove_nulls(&mut prompt_order);
    let removed_references: usize = prompt_order.iter_mut().map(repair_order).sum();
    if removed_lists + removed_references > 0 {
        report.null_prompt_order_lists += removed_lists;
        report.null_prompt_order_references += removed_references;
        set_list(settings, PROMPT_ORDER, &prompt_order);
    }
}

/// Returns how many null references left the entry's `order` list.
fn repair_order(entry: &mut Box<RawValue>) -> usize {
    if !entry.get().contains("null") {
        return 0;
    }
    let Ok(mut fields) = JsonDocument::parse(entry.get().as_bytes()) else {
        return 0;
    };
    let Some(mut order) = list(&fields, ORDER) else {
        return 0;
    };
    let removed = remove_nulls(&mut order);
    if removed > 0 {
        set_list(&mut fields, ORDER, &order);
        *entry = to_raw_value(&fields).expect("a document serializes");
    }
    removed
}

fn raw_field(settings: &JsonDocument, field: &str) -> Option<Box<RawValue>> {
    settings.get(&[field]).ok().flatten()
}

fn list(settings: &JsonDocument, field: &str) -> Option<Vec<Box<RawValue>>> {
    settings.get(&[field]).ok().flatten()
}

fn remove_nulls(list: &mut Vec<Box<RawValue>>) -> usize {
    let before = list.len();
    list.retain(|entry| entry.get() != "null");
    before - list.len()
}

fn set_list(settings: &mut JsonDocument, field: &str, list: &[Box<RawValue>]) {
    settings.set(field, to_raw_value(list).expect("raw JSON serializes"));
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn doc(json: &str) -> JsonDocument {
        JsonDocument::parse(json.as_bytes()).expect("valid JSON document")
    }

    #[test]
    fn normalizes_legacy_main_api_to_openai_and_preserves_other_fields() {
        for legacy in [
            r#""textgenerationwebui""#,
            r#""kobold""#,
            r#""koboldhorde""#,
            r#""novel""#,
            r#""poe""#,
            r#""""#,
            "null",
            "123",
        ] {
            let input = format!(
                r#"{{"main_api":{legacy},"textgenerationwebui_settings":{{"type":"llamacpp"}},"kai_settings":{{"temp":0.7}},"nai_settings":{{"model":"kayra"}}}}"#
            );
            let mut settings = doc(&input);

            let first = repair_prompt_manager_settings(&mut settings);
            assert!(
                first.changed(),
                "expected change for legacy main_api {legacy}"
            );
            assert!(first.normalized_main_api);
            assert!(first.to_string().contains("normalized main_api"));
            assert_eq!(
                settings.to_string(),
                r#"{"main_api":"openai","textgenerationwebui_settings":{"type":"llamacpp"},"kai_settings":{"temp":0.7},"nai_settings":{"model":"kayra"}}"#
            );

            // Idempotent on subsequent calls.
            let second = repair_prompt_manager_settings(&mut settings);
            assert!(!second.changed(), "expected idempotency for {legacy}");
        }
    }

    #[test]
    fn leaves_canonical_or_absent_main_api_untouched() {
        let mut canonical = doc(r#"{"main_api":"openai","theme":"dark"}"#);
        let report = repair_prompt_manager_settings(&mut canonical);
        assert!(!report.changed());
        assert_eq!(
            canonical.to_string(),
            r#"{"main_api":"openai","theme":"dark"}"#
        );

        let mut presets_section = doc(r#"{"oai_settings":{"prompts":[{"identifier":"main"}]}}"#);
        let report = repair_prompt_manager_settings(&mut presets_section);
        assert!(!report.changed());
        assert_eq!(presets_section.get::<Value>(&["main_api"]).unwrap(), None);
    }

    #[test]
    fn repairs_null_prompts_and_legacy_main_api_together() {
        let mut settings = doc(
            r#"{"main_api":"kobold","oai_settings":{"prompts":[null,{"identifier":"main"}],"prompt_order":[null,{"character_id":100001,"order":[null,{"identifier":"main","enabled":true}]}]}}"#,
        );

        let report = repair_prompt_manager_settings(&mut settings);
        assert!(report.changed());
        assert!(report.normalized_main_api);
        assert_eq!(report.null_prompts, 1);
        assert_eq!(report.null_prompt_order_lists, 1);
        assert_eq!(report.null_prompt_order_references, 1);
        assert_eq!(
            settings.get::<String>(&["main_api"]).unwrap().as_deref(),
            Some("openai")
        );
        assert!(!repair_prompt_manager_settings(&mut settings).changed());
    }
}
