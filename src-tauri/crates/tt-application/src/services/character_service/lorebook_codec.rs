use serde_json::Value;
use tt_domain::errors::DomainError;

pub(super) fn character_book_to_world_info(character_book: &Value) -> Result<Value, DomainError> {
    tt_domain::models::world_info::codec::character_book_to_world_info(character_book)
}

pub(super) fn world_info_to_character_book(
    world_name: &str,
    world_info: &Value,
) -> Result<Value, DomainError> {
    tt_domain::models::world_info::codec::world_info_to_character_book(world_name, world_info)
}

#[cfg(test)]
mod tests {
    use super::{character_book_to_world_info, world_info_to_character_book};
    use serde_json::{Value, json};

    #[test]
    fn character_book_to_world_info_builds_world_info_structure() {
        let character_book: Value = serde_json::from_str(
            r#"{
                "name": "Lore",
                "entries": [{
                    "id": 42,
                    "keys": ["alpha", "beta"],
                    "secondary_keys": ["gamma"],
                    "comment": "memo",
                    "content": "content",
                    "constant": true,
                    "insertion_order": 150,
                    "enabled": true,
                    "position": "before_char",
                    "extensions": {
                        "position": 0,
                        "exclude_recursion": true,
                        "prevent_recursion": true,
                        "display_index": 7,
                        "probability": 88,
                        "depth": 6,
                        "role": 2,
                        "triggers": ["hello"],
                        "custom": "value"
                    }
                }]
            }"#,
        )
        .expect("character book json should parse");

        let converted =
            character_book_to_world_info(&character_book).expect("conversion should succeed");
        let entry = converted
            .pointer("/entries/42")
            .expect("converted entry should exist");

        assert_eq!(entry.get("uid").and_then(|value| value.as_i64()), Some(42));
        assert_eq!(entry.get("key"), Some(&json!(["alpha", "beta"])));
        assert_eq!(entry.get("keysecondary"), Some(&json!(["gamma"])));
        assert_eq!(
            entry.get("position").and_then(|value| value.as_i64()),
            Some(0)
        );
        assert_eq!(
            entry
                .get("excludeRecursion")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
        assert_eq!(
            entry
                .get("preventRecursion")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
        assert_eq!(
            entry
                .pointer("/extensions/custom")
                .and_then(|value| value.as_str()),
            Some("value")
        );
        assert_eq!(
            converted.get("originalData"),
            Some(&character_book),
            "original character_book should be preserved"
        );
    }

    #[test]
    fn world_info_to_character_book_merges_original_data_with_current_entries() {
        let original_data = json!({
            "name": "Imported Lore",
            "description": "preserve me",
            "extensions": "future-shape",
            "entries": [{ "id": 1, "keys": ["alpha"], "content": "stale" }]
        });
        let world_info = json!({
            "entries": {
                "7": {
                    "uid": 7,
                    "key": ["beta"],
                    "comment": "memo",
                    "content": "fresh",
                    "order": 33,
                    "position": 1,
                    "disable": false,
                    "extensions": {
                        "custom": "value"
                    }
                }
            },
            "originalData": original_data,
        });

        let converted =
            world_info_to_character_book("Lore", &world_info).expect("conversion should succeed");

        assert_eq!(converted.get("name"), Some(&json!("Lore")));
        assert_eq!(converted.get("description"), Some(&json!("preserve me")));
        assert_eq!(converted.get("extensions"), Some(&json!("future-shape")));
        assert_eq!(converted.pointer("/entries/0/id"), Some(&json!(7)));
        assert_eq!(
            converted.pointer("/entries/0/content"),
            Some(&json!("fresh"))
        );
        assert_eq!(
            converted.pointer("/entries/0/extensions/custom"),
            Some(&json!("value"))
        );
    }
}
