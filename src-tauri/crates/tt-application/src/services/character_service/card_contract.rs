use serde_json::Value;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;

const EMBEDDED_AGENT_PROFILES_VERSION: u64 = 1;

pub(super) fn parse_character_card_json(card_json: &str) -> Result<JsonDocument, DomainError> {
    JsonDocument::parse(card_json.as_bytes()).map_err(invalid_character_card_json)
}

pub(super) fn invalid_character_card_json(error: serde_json::Error) -> DomainError {
    DomainError::InvalidData(format!("Invalid character card JSON: {error}"))
}

/// `json_data` carries the request's copy of the card and is never stored.
pub(super) fn into_character_card_json(mut card: JsonDocument) -> String {
    card.remove("json_data");
    card.to_string()
}

pub(super) fn validate_character_card_schema(card_json: &str) -> Result<(), DomainError> {
    let card_value: Value = serde_json::from_str(card_json).map_err(invalid_character_card_json)?;
    if validate_v1_character_card(&card_value).is_ok()
        || validate_v2_character_card(&card_value).is_ok()
    {
        return Ok(());
    }

    validate_v3_character_card(&card_value)
}

pub(super) fn character_world(card: &JsonDocument) -> Result<Option<String>, DomainError> {
    let world = card
        .get::<Value>(&["data", "extensions", "world"])
        .map_err(invalid_character_card_json)?;
    Ok(world
        .as_ref()
        .and_then(Value::as_str)
        .filter(|world| !world.is_empty())
        .map(str::to_owned))
}

pub(super) fn set_character_world(card: &mut JsonDocument, world: &str) -> Result<(), DomainError> {
    card.object_entry(&["data", "extensions"])
        .map_err(invalid_character_card_json)?
        .set("world", &Value::from(world));
    Ok(())
}

pub(super) fn unset_private_fields(card: &mut JsonDocument) -> Result<(), DomainError> {
    card.set("fav", &Value::Bool(false));
    card.remove("chat");
    if let Some(extensions) = card
        .object_mut(&["data", "extensions"])
        .map_err(invalid_character_card_json)?
    {
        extensions.set("fav", &Value::Bool(false));
    }
    Ok(())
}

pub(super) fn sanitize_agent_profiles_for_export(
    card: &mut JsonDocument,
) -> Result<(), DomainError> {
    for extensions in [&["data", "extensions"][..], &["extensions"]] {
        sanitize_agent_profile_package_in(card, extensions).map_err(invalid_character_card_json)?;
    }
    Ok(())
}

fn sanitize_agent_profile_package_in(
    card: &mut JsonDocument,
    extensions: &[&str],
) -> serde_json::Result<()> {
    let Some(tauritavern) = card.object_mut(&[extensions, &["tauritavern"]].concat())? else {
        return Ok(());
    };
    let Some(mut package) = tauritavern.get::<Value>(&["agentProfiles"])? else {
        return Ok(());
    };
    match sanitize_agent_profile_package(&mut package) {
        Ok(true) => tauritavern.set("agentProfiles", &package),
        Ok(false) => {}
        Err(error) => {
            tracing::error!(
                target: tt_contracts::observability::USER_VISIBLE_ERROR,
                "Exporting character without malformed embedded Agent Profiles: {}",
                error
            );
            tauritavern.remove("agentProfiles");
        }
    }
    Ok(())
}

/// Returns whether any profile changed.
fn sanitize_agent_profile_package(package: &mut Value) -> Result<bool, DomainError> {
    let Some(package) = package.as_object_mut() else {
        return Err(DomainError::InvalidData(
            "Character payload tauritavern.agentProfiles must be an object".to_string(),
        ));
    };
    if package.get("version").and_then(Value::as_u64) != Some(EMBEDDED_AGENT_PROFILES_VERSION) {
        return Err(DomainError::InvalidData(
            "Character payload tauritavern.agentProfiles.version must be 1".to_string(),
        ));
    }
    let Some(items) = package.get_mut("items") else {
        return Err(DomainError::InvalidData(
            "Character payload tauritavern.agentProfiles.items must be an array".to_string(),
        ));
    };
    let Some(items) = items.as_array_mut() else {
        return Err(DomainError::InvalidData(
            "Character payload tauritavern.agentProfiles.items must be an array".to_string(),
        ));
    };
    let mut changed = false;
    for item in items {
        changed |= sanitize_agent_profile_item(item)?;
    }
    Ok(changed)
}

fn sanitize_agent_profile_item(item: &mut Value) -> Result<bool, DomainError> {
    let Some(item) = item.as_object_mut() else {
        return Err(DomainError::InvalidData(
            "Character payload embedded Agent Profile item must be an object".to_string(),
        ));
    };
    let Some(profile) = item.get_mut("profile") else {
        return Err(DomainError::InvalidData(
            "Character payload embedded Agent Profile item.profile must be an object".to_string(),
        ));
    };
    let Some(profile) = profile.as_object_mut() else {
        return Err(DomainError::InvalidData(
            "Character payload embedded Agent Profile must be an object".to_string(),
        ));
    };
    let uses_connection = profile
        .get("model")
        .and_then(Value::as_object)
        .and_then(|model| model.get("mode"))
        .and_then(Value::as_str)
        == Some("connectionRef");
    if uses_connection {
        profile.insert(
            "model".to_string(),
            serde_json::json!({ "mode": "requiresConfiguration" }),
        );
    }
    Ok(uses_connection)
}

fn validate_v1_character_card(card_value: &Value) -> Result<(), DomainError> {
    for field in [
        "name",
        "description",
        "personality",
        "scenario",
        "first_mes",
        "mes_example",
    ] {
        if card_value.get(field).is_none() {
            return Err(missing_character_card_field(field));
        }
    }

    Ok(())
}

fn validate_v2_character_card(card_value: &Value) -> Result<(), DomainError> {
    if card_value.get("spec").and_then(Value::as_str) != Some("chara_card_v2") {
        return Err(invalid_character_card_field("spec"));
    }

    if card_value.get("spec_version").and_then(Value::as_str) != Some("2.0") {
        return Err(invalid_character_card_field("spec_version"));
    }

    let Some(data) = card_value.get("data").and_then(Value::as_object) else {
        return Err(missing_character_card_field("data"));
    };

    for field in [
        "name",
        "description",
        "personality",
        "scenario",
        "first_mes",
        "mes_example",
        "creator_notes",
        "system_prompt",
        "post_history_instructions",
        "alternate_greetings",
        "tags",
        "creator",
        "character_version",
        "extensions",
    ] {
        if !data.contains_key(field) {
            return Err(missing_character_card_field(&format!("data.{}", field)));
        }
    }

    if !data.get("alternate_greetings").is_some_and(Value::is_array) {
        return Err(invalid_character_card_field("data.alternate_greetings"));
    }

    if !data.get("tags").is_some_and(Value::is_array) {
        return Err(invalid_character_card_field("data.tags"));
    }

    if !data.get("extensions").is_some_and(is_javascript_object) {
        return Err(invalid_character_card_field("data.extensions"));
    }

    if let Some(character_book) = data
        .get("character_book")
        .filter(|value| !is_javascript_falsy(value))
    {
        if character_book.get("extensions").is_none() {
            return Err(missing_character_card_field(
                "data.character_book.extensions",
            ));
        }

        if character_book.get("entries").is_none() {
            return Err(missing_character_card_field("data.character_book.entries"));
        }

        if !character_book
            .get("extensions")
            .is_some_and(is_javascript_object)
        {
            return Err(invalid_character_card_field(
                "data.character_book.extensions",
            ));
        }

        if !character_book.get("entries").is_some_and(Value::is_array) {
            return Err(invalid_character_card_field("data.character_book.entries"));
        }
    }

    Ok(())
}

fn validate_v3_character_card(card_value: &Value) -> Result<(), DomainError> {
    if card_value.get("spec").and_then(Value::as_str) != Some("chara_card_v3") {
        return Err(invalid_character_card_field("spec"));
    }

    let spec_version = card_value
        .get("spec_version")
        .and_then(character_card_spec_version);

    if !spec_version.is_some_and(|value| (3.0..4.0).contains(&value)) {
        return Err(invalid_character_card_field("spec_version"));
    }

    if !card_value
        .get("data")
        .is_some_and(|value| !is_javascript_falsy(value) && is_javascript_object(value))
    {
        return Err(missing_character_card_field("data"));
    }

    Ok(())
}

fn character_card_spec_version(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(string) if string.trim().is_empty() => Some(0.0),
        Value::String(string) => string.trim().parse::<f64>().ok(),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        Value::Null => Some(0.0),
        _ => None,
    }
}

fn is_javascript_object(value: &Value) -> bool {
    matches!(value, Value::Null | Value::Array(_) | Value::Object(_))
}

fn is_javascript_falsy(value: &Value) -> bool {
    matches!(value, Value::Null | Value::Bool(false))
        || value.as_f64() == Some(0.0)
        || value.as_str() == Some("")
}

fn missing_character_card_field(field: &str) -> DomainError {
    DomainError::InvalidData(format!("Character card field {} is required", field))
}

fn invalid_character_card_field(field: &str) -> DomainError {
    DomainError::InvalidData(format!("Character card field {} is invalid", field))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tt_domain::errors::DomainError;

    use super::{
        parse_character_card_json, sanitize_agent_profiles_for_export,
        validate_character_card_schema,
    };

    /// Pure V2 card with NO top-level V1 fields so `validate_v1_character_card` does not short-circuit.
    fn pure_v2_card() -> Value {
        json!({
            "spec": "chara_card_v2",
            "spec_version": "2.0",
            "data": {
                "name": "Alice",
                "description": "desc",
                "personality": "calm",
                "scenario": "library",
                "first_mes": "hello",
                "mes_example": "",
                "creator_notes": "",
                "system_prompt": "",
                "post_history_instructions": "",
                "alternate_greetings": [],
                "tags": [],
                "creator": "author",
                "character_version": "1.0",
                "extensions": {}
            }
        })
    }

    fn validate_value(value: &Value) -> Result<(), DomainError> {
        let json = serde_json::to_string(value).expect("serialize card value");
        validate_character_card_schema(&json)
    }

    #[test]
    fn pure_v2_card_validates_all_14_required_fields_and_extensions_js_object_semantics() {
        let base = pure_v2_card();
        validate_value(&base).expect("valid pure V2 card must pass");

        let required_fields = [
            "name",
            "description",
            "personality",
            "scenario",
            "first_mes",
            "mes_example",
            "creator_notes",
            "system_prompt",
            "post_history_instructions",
            "alternate_greetings",
            "tags",
            "creator",
            "character_version",
            "extensions",
        ];
        assert_eq!(required_fields.len(), 14);

        for field in required_fields {
            let mut card = base.clone();
            card["data"].as_object_mut().unwrap().remove(field);
            assert!(
                matches!(validate_value(&card), Err(DomainError::InvalidData(_))),
                "pure V2 card missing data.{field} must fail"
            );
        }

        // Wrong spec / spec_version / non-object data must fail.
        for mutate in [
            |card: &mut Value| card["spec"] = json!("chara_card_v1"),
            |card: &mut Value| card["spec_version"] = json!("2.1"),
            |card: &mut Value| card["data"] = json!(null),
            |card: &mut Value| card["data"]["alternate_greetings"] = json!("not-an-array"),
            |card: &mut Value| card["data"]["tags"] = json!({}),
        ] {
            let mut card = base.clone();
            mutate(&mut card);
            assert!(
                matches!(validate_value(&card), Err(DomainError::InvalidData(_))),
                "invalid V2 shape must fail: {card}"
            );
        }

        // Upstream JS `typeof value === "object"` semantics for data.extensions:
        // object, array, and null satisfy `typeof x === "object"`; primitives do not.
        for accepted in [json!({}), json!([]), json!(null)] {
            let mut card = base.clone();
            card["data"]["extensions"] = accepted.clone();
            validate_value(&card)
                .unwrap_or_else(|err| panic!("JS object value {accepted} should pass: {err}"));
        }
        for rejected in [json!("string"), json!(42), json!(true), json!(false)] {
            let mut card = base.clone();
            card["data"]["extensions"] = rejected.clone();
            assert!(
                matches!(validate_value(&card), Err(DomainError::InvalidData(_))),
                "primitive data.extensions {rejected} must be rejected"
            );
        }
    }

    #[test]
    fn pure_v2_character_book_passes_falsy_values_and_validates_truthy_structure() {
        let base = pure_v2_card();

        // Falsy character_book values bypass structural checks.
        for falsy in [json!(null), json!(false), json!(0), json!(0.0), json!("")] {
            let mut card = base.clone();
            card["data"]["character_book"] = falsy.clone();
            validate_value(&card).unwrap_or_else(|err| {
                panic!("falsy character_book {falsy} should pass through: {err}")
            });
        }

        // Valid truthy character_book passes.
        for valid_ext in [json!({}), json!([]), json!(null)] {
            let mut card = base.clone();
            card["data"]["character_book"] = json!({
                "extensions": valid_ext,
                "entries": []
            });
            validate_value(&card).expect("valid character_book must pass");
        }

        // Truthy values missing extensions/entries or having invalid types fail.
        for invalid_book in [
            json!({ "entries": [] }),
            json!({ "extensions": {} }),
            json!({ "extensions": "primitive", "entries": [] }),
            json!({ "extensions": 123, "entries": [] }),
            json!({ "extensions": true, "entries": [] }),
            json!({ "extensions": {}, "entries": {} }),
            json!({ "extensions": {}, "entries": "not-array" }),
            json!({ "extensions": {}, "entries": null }),
            json!(true),
            json!(1),
            json!("non-empty"),
            json!([]),
        ] {
            let mut card = base.clone();
            card["data"]["character_book"] = invalid_book.clone();
            assert!(
                matches!(validate_value(&card), Err(DomainError::InvalidData(_))),
                "invalid truthy character_book {invalid_book} must fail"
            );
        }
    }

    #[test]
    fn pure_v3_card_validates_spec_version_range_and_rejects_null_or_primitive_data() {
        // Accepted spec_version values in [3.0, 4.0)
        for version in [
            json!("3.0"),
            json!("3.5"),
            json!("3.99"),
            json!(" 3.25 "),
            json!(3),
            json!(3.0),
            json!(3.99),
        ] {
            let card = json!({
                "spec": "chara_card_v3",
                "spec_version": version,
                "data": {}
            });
            validate_value(&card)
                .unwrap_or_else(|err| panic!("V3 spec_version {version} must pass: {err}"));
        }

        // Rejected spec_version values outside [3.0, 4.0) or JS-coerced to 0/1/NaN
        for version in [
            json!("2.9"),
            json!("2.999"),
            json!("4.0"),
            json!("4.1"),
            json!(2.9),
            json!(4.0),
            json!(""),
            json!("   "),
            json!("abc"),
            json!(null),
            json!(true),
            json!(false),
            json!([]),
            json!({}),
        ] {
            let card = json!({
                "spec": "chara_card_v3",
                "spec_version": version,
                "data": {}
            });
            let err = validate_value(&card)
                .expect_err(&format!("V3 spec_version {version} must be rejected"));
            assert!(
                err.to_string().contains("spec_version"),
                "expected spec_version error for {version}, got: {err}"
            );
        }

        // Wrong spec is rejected even with valid spec_version and data.
        let bad_spec = json!({
            "spec": "chara_card_v4",
            "spec_version": "3.0",
            "data": {}
        });
        assert!(
            validate_value(&bad_spec)
                .unwrap_err()
                .to_string()
                .contains("spec")
        );

        // data: null (falsy) and primitives/missing data are rejected.
        for bad_data in [
            json!(null),
            json!(false),
            json!(0),
            json!(""),
            json!("text"),
            json!(42),
            json!(true),
        ] {
            let card = json!({
                "spec": "chara_card_v3",
                "spec_version": "3.0",
                "data": bad_data
            });
            let err =
                validate_value(&card).expect_err(&format!("V3 data={bad_data} must be rejected"));
            assert!(
                err.to_string().contains("data"),
                "expected data error for {bad_data}, got: {err}"
            );
        }

        let missing_data = json!({
            "spec": "chara_card_v3",
            "spec_version": "3.0"
        });
        assert!(
            validate_value(&missing_data)
                .unwrap_err()
                .to_string()
                .contains("data")
        );
    }

    #[test]
    fn export_sanitization_strips_connection_ref_and_malformed_agent_profile_bundles() {
        let mut card = parse_character_card_json(
            &json!({
                "extensions": {
                    "tauritavern": {
                        "keepTop": true,
                        "agentProfiles": {
                            "version": 1,
                            "items": [
                                {
                                    "id": "p1",
                                    "profile": {
                                        "name": "Bound",
                                        "model": {
                                            "mode": "connectionRef",
                                            "connectionRef": "conn-secret-1",
                                            "modelId": "gpt-4o"
                                        }
                                    }
                                },
                                {
                                    "id": "p2",
                                    "profile": {
                                        "name": "Snapshot",
                                        "model": {
                                            "mode": "currentPromptSnapshot"
                                        }
                                    }
                                }
                            ]
                        }
                    }
                },
                "data": {
                    "extensions": {
                        "tauritavern": {
                            "keepData": true,
                            "agentProfiles": {
                                "version": 1,
                                "items": [
                                    {
                                        "id": "p3",
                                        "profile": {
                                            "model": {
                                                "mode": "connectionRef",
                                                "connectionRef": "conn-secret-2",
                                                "modelId": "claude-sonnet"
                                            }
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            })
            .to_string(),
        )
        .expect("parse card");

        sanitize_agent_profiles_for_export(&mut card).expect("sanitize export");
        let sanitized: Value = serde_json::from_str(&card.to_string()).expect("parse sanitized");

        for pointer in [
            "/extensions/tauritavern/agentProfiles/items/0/profile/model",
            "/data/extensions/tauritavern/agentProfiles/items/0/profile/model",
        ] {
            let model = sanitized.pointer(pointer).expect("sanitized model present");
            assert_eq!(model, &json!({ "mode": "requiresConfiguration" }));
            assert!(model.get("connectionRef").is_none());
            assert!(model.get("modelId").is_none());
        }
        assert_eq!(
            sanitized.pointer("/extensions/tauritavern/agentProfiles/items/1/profile/model"),
            Some(&json!({ "mode": "currentPromptSnapshot" }))
        );
        assert_eq!(sanitized["extensions"]["tauritavern"]["keepTop"], true);
        assert_eq!(
            sanitized["data"]["extensions"]["tauritavern"]["keepData"],
            true
        );

        // Malformed bundles at top-level extensions.tauritavern.agentProfiles are stripped
        // without failing export or touching sibling keys.
        let malformed_bundles = [
            json!("not-an-object"),
            json!([]),
            json!({ "version": 2, "items": [] }),
            json!({ "version": "1", "items": [] }),
            json!({ "version": 1 }),
            json!({ "version": 1, "items": "not-an-array" }),
            json!({ "version": 1, "items": ["not-an-object"] }),
            json!({ "version": 1, "items": [{ "id": "missing-profile" }] }),
            json!({ "version": 1, "items": [{ "profile": "not-an-object" }] }),
        ];

        for bundle in malformed_bundles {
            let mut malformed = parse_character_card_json(
                &json!({
                    "extensions": {
                        "tauritavern": {
                            "preserved": "ok",
                            "agentProfiles": bundle
                        }
                    }
                })
                .to_string(),
            )
            .expect("parse malformed card");

            sanitize_agent_profiles_for_export(&mut malformed)
                .expect("malformed bundle should be stripped rather than abort export");

            let out: Value = serde_json::from_str(&malformed.to_string()).expect("parse output");
            assert!(
                out.pointer("/extensions/tauritavern/agentProfiles")
                    .is_none(),
                "malformed bundle must be stripped: {out}"
            );
            assert_eq!(out["extensions"]["tauritavern"]["preserved"], "ok");
        }
    }
}
