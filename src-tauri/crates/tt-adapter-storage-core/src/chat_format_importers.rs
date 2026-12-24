use chrono::Utc;
use serde_json::{Value, json};

use tt_domain::errors::DomainError;

use crate::chat_jsonl::{parse_header, read_header_record};

fn default_header() -> Value {
    json!({
        "chat_metadata": {},
        "user_name": "unused",
        "character_name": "unused",
    })
}

fn make_message(name: &str, is_user: bool, mes: &str) -> Value {
    json!({
        "name": name,
        "is_user": is_user,
        "send_date": Utc::now().to_rfc3339(),
        "mes": mes,
        "extra": {},
    })
}

fn is_js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

fn flatten_chub_line(line: &str) -> Result<(std::borrow::Cow<'_, str>, bool), DomainError> {
    if !line.contains("\"message\"") {
        return Ok((std::borrow::Cow::Borrowed(line), false));
    }
    let Ok(mut value) = serde_json::from_str::<Value>(line) else {
        return Ok((std::borrow::Cow::Borrowed(line), false));
    };

    if value.is_null() {
        return Err(DomainError::InvalidData(
            "Failed to flatten Chub chat data".to_string(),
        ));
    }

    let mut changed = false;
    if let Some(object) = value.as_object_mut() {
        if let Some(mes_value) = object.get_mut("mes") {
            let message_value = mes_value
                .as_object()
                .and_then(|message| message.get("message"))
                .filter(|message| is_js_truthy(Some(message)))
                .cloned();
            if let Some(message_value) = message_value {
                *mes_value = message_value;
                changed = true;
            }
        }

        if let Some(swipes_value) = object.get_mut("swipes")
            && let Some(swipes) = swipes_value.as_array_mut()
        {
            for swipe in swipes {
                let message_value = swipe
                    .as_object()
                    .and_then(|entry| entry.get("message"))
                    .filter(|message| is_js_truthy(Some(message)))
                    .cloned();
                if let Some(message_value) = message_value {
                    *swipe = message_value;
                    changed = true;
                }
            }
        }
    }

    if !changed {
        return Ok((std::borrow::Cow::Borrowed(line), false));
    }

    let serialized = serde_json::to_string(&value).map_err(|e| {
        DomainError::InternalError(format!("Failed to serialize flattened chat line: {}", e))
    })?;
    Ok((std::borrow::Cow::Owned(serialized), true))
}

fn flatten_chub_jsonl(data: &str) -> Result<(String, bool), DomainError> {
    if memchr::memmem::find(data.as_bytes(), b"\"message\"").is_none() {
        return Ok((String::new(), false));
    }
    let mut changed = false;
    let mut lines = Vec::new();

    for line in data.split('\n') {
        let (flattened, line_changed) = flatten_chub_line(line)?;
        changed |= line_changed;
        lines.push(flattened);
    }

    if !changed {
        return Ok((String::new(), false));
    }
    Ok((lines.join("\n"), true))
}

fn import_ooba_payload(
    user_name: &str,
    character_name: &str,
    data: &Value,
) -> Result<Vec<Value>, DomainError> {
    let messages = data
        .get("data_visible")
        .and_then(Value::as_array)
        .ok_or_else(|| DomainError::InvalidData("Invalid Ooba chat format".to_string()))?;

    let mut payload = vec![default_header()];
    for pair in messages {
        let Some(items) = pair.as_array() else {
            continue;
        };

        if let Some(user_message) = items.first().and_then(Value::as_str)
            && !user_message.is_empty()
        {
            payload.push(make_message(user_name, true, user_message));
        }

        if let Some(character_message) = items.get(1).and_then(Value::as_str)
            && !character_message.is_empty()
        {
            payload.push(make_message(character_name, false, character_message));
        }
    }

    Ok(payload)
}

fn import_agnai_payload(
    user_name: &str,
    character_name: &str,
    data: &Value,
) -> Result<Vec<Value>, DomainError> {
    let messages = data
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| DomainError::InvalidData("Invalid Agnai chat format".to_string()))?;

    let mut payload = vec![default_header()];
    for message in messages {
        // Match SillyTavern upstream semantics: `!!message.userId`
        let is_user = is_js_truthy(message.get("userId"));
        let text = message
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or_default();
        payload.push(make_message(
            if is_user { user_name } else { character_name },
            is_user,
            text,
        ));
    }

    Ok(payload)
}

fn import_cai_payloads(
    user_name: &str,
    character_name: &str,
    data: &Value,
) -> Result<Vec<Vec<Value>>, DomainError> {
    let histories = data
        .get("histories")
        .and_then(Value::as_object)
        .and_then(|entry| entry.get("histories"))
        .and_then(Value::as_array)
        .ok_or_else(|| DomainError::InvalidData("Invalid CAI chat format".to_string()))?;

    let payloads = histories
        .iter()
        .map(|history| {
            let mut payload = vec![default_header()];
            let messages = history
                .get("msgs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for message in messages {
                let is_user = message
                    .get("src")
                    .and_then(Value::as_object)
                    .and_then(|src| src.get("is_human"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let text = message
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                payload.push(make_message(
                    if is_user { user_name } else { character_name },
                    is_user,
                    text,
                ));
            }
            payload
        })
        .collect();

    Ok(payloads)
}

fn import_kobold_payload(data: &Value) -> Result<Vec<Value>, DomainError> {
    let settings = data
        .get("savedsettings")
        .and_then(Value::as_object)
        .ok_or_else(|| DomainError::InvalidData("Invalid Kobold chat format".to_string()))?;

    let user_name = settings
        .get("chatname")
        .and_then(Value::as_str)
        .unwrap_or("User");
    let character_name = settings
        .get("chatopponent")
        .and_then(Value::as_str)
        .unwrap_or("Character")
        .split("||$||")
        .next()
        .unwrap_or("Character");

    const INPUT_TOKEN: &str = "{{[INPUT]}}";
    const OUTPUT_TOKEN: &str = "{{[OUTPUT]}}";

    let mut payload = vec![default_header()];
    if let Some(prompt) = data.get("prompt").and_then(Value::as_str) {
        let is_user = prompt.contains(INPUT_TOKEN);
        let message = prompt
            .replace(INPUT_TOKEN, "")
            .replace(OUTPUT_TOKEN, "")
            .trim()
            .to_string();
        payload.push(make_message(
            if is_user { user_name } else { character_name },
            is_user,
            &message,
        ));
    }

    let actions = data
        .get("actions")
        .and_then(Value::as_array)
        .ok_or_else(|| DomainError::InvalidData("Invalid Kobold chat format".to_string()))?;
    for action in actions {
        let text = action.as_str().unwrap_or_default();
        let is_user = text.contains(INPUT_TOKEN);
        let message = text
            .replace(INPUT_TOKEN, "")
            .replace(OUTPUT_TOKEN, "")
            .trim()
            .to_string();
        payload.push(make_message(
            if is_user { user_name } else { character_name },
            is_user,
            &message,
        ));
    }

    Ok(payload)
}

fn import_risu_payload(
    user_name: &str,
    character_name: &str,
    data: &Value,
) -> Result<Vec<Value>, DomainError> {
    let messages = data
        .get("data")
        .and_then(Value::as_object)
        .and_then(|entry| entry.get("message"))
        .and_then(Value::as_array)
        .ok_or_else(|| DomainError::InvalidData("Invalid RisuAI chat format".to_string()))?;

    let mut payload = vec![default_header()];
    for message in messages {
        let is_user = message
            .get("role")
            .and_then(Value::as_str)
            .map(|role| role == "user")
            .unwrap_or(false);
        let send_date = message
            .get("time")
            .and_then(Value::as_i64)
            .map(|epoch_ms| {
                chrono::DateTime::<Utc>::from_timestamp_millis(epoch_ms)
                    .unwrap_or_else(Utc::now)
                    .to_rfc3339()
            })
            .unwrap_or_else(|| Utc::now().to_rfc3339());

        payload.push(json!({
            "name": message
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(if is_user { user_name } else { character_name }),
            "is_user": is_user,
            "send_date": send_date,
            "mes": message.get("data").and_then(Value::as_str).unwrap_or_default(),
            "extra": {},
        }));
    }

    Ok(payload)
}

/// Import one or more chat payloads from JSON formats supported by SillyTavern.
pub fn import_chat_payloads_from_json(
    data: &Value,
    user_name: &str,
    character_name: &str,
) -> Result<Vec<Vec<Value>>, DomainError> {
    if data.get("savedsettings").is_some() {
        return Ok(vec![import_kobold_payload(data)?]);
    }

    if data.get("histories").is_some() {
        return import_cai_payloads(user_name, character_name, data);
    }

    if data.get("data_visible").and_then(Value::as_array).is_some() {
        return Ok(vec![import_ooba_payload(user_name, character_name, data)?]);
    }

    if data.get("messages").and_then(Value::as_array).is_some() {
        return Ok(vec![import_agnai_payload(user_name, character_name, data)?]);
    }

    if data.get("type").and_then(Value::as_str) == Some("risuChat") {
        return Ok(vec![import_risu_payload(user_name, character_name, data)?]);
    }

    Err(DomainError::InvalidData(
        "Unsupported chat import JSON format".to_string(),
    ))
}

/// Import a SillyTavern JSONL payload (with Chub flattening compatibility).
pub fn import_chat_jsonl_bytes(data: &str) -> Result<Vec<u8>, DomainError> {
    let (header, _) = read_header_record(&mut data.as_bytes())?.ok_or_else(|| {
        DomainError::InvalidData("Unsupported chat import JSONL format: no header".to_string())
    })?;
    validate_import_header(&header)?;

    let Ok((flattened, changed)) = flatten_chub_jsonl(data) else {
        return Ok(data.as_bytes().to_vec());
    };

    if changed {
        Ok(flattened.into_bytes())
    } else {
        Ok(data.as_bytes().to_vec())
    }
}

/// Validate the SillyTavern JSONL header without loading the remaining payload.
pub fn validate_import_header(bytes: &[u8]) -> Result<(), DomainError> {
    let header = parse_header(bytes)?;
    let is_valid_header = header
        .get("user_name")
        .or_else(|| header.get("name"))
        .or_else(|| header.get("chat_metadata"))
        .is_some();
    if !is_valid_header {
        return Err(DomainError::InvalidData(
            "Unsupported chat import JSONL format".to_string(),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use serde_json::json;

    #[test]
    fn import_agnai_treats_string_user_id_as_user_message() {
        let payload = json!({
            "messages": [
                { "userId": "u-1", "msg": "Hello" },
                { "msg": "Hi there" }
            ]
        });

        let imported = import_chat_payloads_from_json(&payload, "User", "Assistant")
            .expect("agnai payload should import");

        assert_eq!(imported.len(), 1);
        let chat = &imported[0];

        assert_eq!(chat.len(), 3);
        assert_eq!(chat[1].get("is_user").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(chat[1].get("name").and_then(|v| v.as_str()), Some("User"));
        assert_eq!(
            chat[2].get("name").and_then(|v| v.as_str()),
            Some("Assistant")
        );
    }

    #[test]
    fn import_agnai_handles_js_falsy_and_truthy_user_ids() {
        let payload = json!({
            "messages": [
                { "userId": "u-1", "msg": "str-truthy" },
                { "userId": true, "msg": "bool-true" },
                { "userId": 42, "msg": "num-nonzero" },
                { "userId": [], "msg": "empty-array-truthy" },
                { "userId": {}, "msg": "empty-obj-truthy" },
                { "msg": "missing" },
                { "userId": null, "msg": "null-falsy" },
                { "userId": false, "msg": "bool-false" },
                { "userId": 0, "msg": "zero-falsy" },
                { "userId": "", "msg": "empty-str-falsy" }
            ]
        });

        let imported = import_chat_payloads_from_json(&payload, "User", "Assistant")
            .expect("agnai payload should import");

        assert_eq!(imported.len(), 1);
        let chat = &imported[0];
        assert_eq!(chat.len(), 11);

        let expected: [(&str, bool, &str); 10] = [
            ("User", true, "str-truthy"),
            ("User", true, "bool-true"),
            ("User", true, "num-nonzero"),
            ("User", true, "empty-array-truthy"),
            ("User", true, "empty-obj-truthy"),
            ("Assistant", false, "missing"),
            ("Assistant", false, "null-falsy"),
            ("Assistant", false, "bool-false"),
            ("Assistant", false, "zero-falsy"),
            ("Assistant", false, "empty-str-falsy"),
        ];
        for (idx, (exp_name, exp_is_user, exp_mes)) in expected.iter().enumerate() {
            let msg = &chat[idx + 1];
            assert_eq!(msg.get("name").and_then(Value::as_str), Some(*exp_name));
            assert_eq!(
                msg.get("is_user").and_then(Value::as_bool),
                Some(*exp_is_user)
            );
            assert_eq!(msg.get("mes").and_then(Value::as_str), Some(*exp_mes));
        }
    }

    #[test]
    fn import_chat_jsonl_validates_headers_and_rejects_empty_headerless_or_corrupt() {
        for valid_header in [
            r#"{"user_name":"You"}"#,
            r#"{"name":"Alice"}"#,
            r#"{"chat_metadata":{}}"#,
        ] {
            let input = format!("{valid_header}\n{{\"name\":\"Alice\",\"mes\":\"hello\"}}\n");
            let out = import_chat_jsonl_bytes(&input).expect("valid header should pass");
            assert_eq!(out, input.as_bytes());
        }

        for invalid in [
            "",
            "   \n\t\n",
            r#"{"unrelated":1}"#,
            "{not valid json}\n",
            r#"{"chat_metadata":{"integrity":123}}"#,
            r#"{"chat_metadata":{"integrity":""}}"#,
        ] {
            let err = import_chat_jsonl_bytes(invalid).expect_err("invalid JSONL must fail");
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "input {invalid:?} returned {err:?}"
            );
        }
    }

    #[test]
    fn import_chat_jsonl_flattens_chub_nested_messages_without_js_falsy_overwrite_and_fast_paths_plain()
     {
        // Fast path: non-Chub payload without `"message"` stays byte-for-byte identical.
        let plain =
            "{\"chat_metadata\":  {  \"z\": 1, \"a\": 2 }}\n{\"name\":\"Alice\",\"mes\":\"hi\"}\n";
        let plain_out = import_chat_jsonl_bytes(plain).expect("plain jsonl imports");
        assert_eq!(plain_out, plain.as_bytes());

        // Chub payload with truthy nested mes.message and swipes[].message plus JS-falsy values.
        let chub = concat!(
            r#"{"user_name":"You","chat_metadata":{}}"#,
            "\n",
            r#"{"name":"Alice","mes":{"message":"Flattened primary"},"swipes":[{"message":"Swipe A"},"Plain B",{"message":"Swipe C"}]}"#,
            "\n",
            r#"{"name":"Alice","mes":{"message":""},"swipes":[{"message":""},{"message":0},{"message":false},{"message":null}]}"#,
            "\n",
            r#"{"name":"Alice","mes":{"message":0}}"#,
            "\n",
            r#"{"name":"Alice","mes":{"message":false}}"#,
            "\n",
            r#"{"name":"Alice","mes":{"message":null}}"#,
            "\n"
        );

        let flattened_bytes = import_chat_jsonl_bytes(chub).expect("chub jsonl imports");
        let flattened_str = String::from_utf8(flattened_bytes).expect("utf-8 output");
        let lines: Vec<Value> = flattened_str
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json line"))
            .collect();
        assert_eq!(lines.len(), 6);

        // Truthy nested fields flattened cleanly.
        assert_eq!(lines[1]["mes"], json!("Flattened primary"));
        assert_eq!(lines[1]["swipes"], json!(["Swipe A", "Plain B", "Swipe C"]));

        // JS-falsy values (`""`, `0`, `false`, `null`) must NOT overwrite mes or swipes[].
        assert_eq!(lines[2]["mes"], json!({"message": ""}));
        assert_eq!(
            lines[2]["swipes"],
            json!([
                {"message": ""},
                {"message": 0},
                {"message": false},
                {"message": null}
            ])
        );
        assert_eq!(lines[3]["mes"], json!({"message": 0}));
        assert_eq!(lines[4]["mes"], json!({"message": false}));
        assert_eq!(lines[5]["mes"], json!({"message": null}));
    }

    #[test]
    fn import_ooba_skips_empty_slots_and_preserves_order() {
        let payload = json!({
            "data_visible": [
                ["Hello!", "Greetings!"],
                ["", "Char only"],
                ["User only", ""],
                ["", ""],
                "ignored-non-array"
            ]
        });

        let imported = import_chat_payloads_from_json(&payload, "You", "Aria")
            .expect("ooba payload should import");
        assert_eq!(imported.len(), 1);
        let chat = &imported[0];
        assert_eq!(chat.len(), 5);
        assert_eq!(chat[1]["is_user"], json!(true));
        assert_eq!(chat[1]["name"], json!("You"));
        assert_eq!(chat[1]["mes"], json!("Hello!"));
        assert_eq!(chat[2]["is_user"], json!(false));
        assert_eq!(chat[2]["name"], json!("Aria"));
        assert_eq!(chat[2]["mes"], json!("Greetings!"));
        assert_eq!(chat[3]["is_user"], json!(false));
        assert_eq!(chat[3]["mes"], json!("Char only"));
        assert_eq!(chat[4]["is_user"], json!(true));
        assert_eq!(chat[4]["mes"], json!("User only"));
    }

    #[test]
    fn import_cai_splits_multiple_histories_and_maps_is_human_roles() {
        let payload = json!({
            "histories": {
                "histories": [
                    {
                        "msgs": [
                            { "src": { "is_human": true }, "text": "H1 user" },
                            { "src": { "is_human": false }, "text": "H1 bot" }
                        ]
                    },
                    {
                        "msgs": [
                            { "text": "H2 missing src defaults to bot" }
                        ]
                    }
                ]
            }
        });

        let imported = import_chat_payloads_from_json(&payload, "You", "Bot")
            .expect("cai payload should import");
        assert_eq!(imported.len(), 2);

        assert_eq!(imported[0].len(), 3);
        assert_eq!(imported[0][1]["is_user"], json!(true));
        assert_eq!(imported[0][1]["name"], json!("You"));
        assert_eq!(imported[0][1]["mes"], json!("H1 user"));
        assert_eq!(imported[0][2]["is_user"], json!(false));
        assert_eq!(imported[0][2]["name"], json!("Bot"));
        assert_eq!(imported[0][2]["mes"], json!("H1 bot"));

        assert_eq!(imported[1].len(), 2);
        assert_eq!(imported[1][1]["is_user"], json!(false));
        assert_eq!(imported[1][1]["name"], json!("Bot"));
        assert_eq!(
            imported[1][1]["mes"],
            json!("H2 missing src defaults to bot")
        );

        let bad_cai = json!({ "histories": { "wrong": [] } });
        assert!(matches!(
            import_chat_payloads_from_json(&bad_cai, "You", "Bot"),
            Err(DomainError::InvalidData(_))
        ));
    }

    #[test]
    fn import_kobold_splits_opponent_strips_tokens_and_rejects_missing_actions() {
        let payload = json!({
            "savedsettings": {
                "chatname": "Hero",
                "chatopponent": "Elena||$||ExtraAlias"
            },
            "prompt": "{{[OUTPUT]}}  Welcome traveler.  ",
            "actions": [
                "{{[INPUT]}}  Hello Elena!  ",
                "{{[OUTPUT]}} Nice to meet you.{{[OUTPUT]}}"
            ]
        });

        let imported = import_chat_payloads_from_json(&payload, "IgnoredUser", "IgnoredChar")
            .expect("kobold payload should import");
        assert_eq!(imported.len(), 1);
        let chat = &imported[0];
        assert_eq!(chat.len(), 4);

        assert_eq!(chat[1]["is_user"], json!(false));
        assert_eq!(chat[1]["name"], json!("Elena"));
        assert_eq!(chat[1]["mes"], json!("Welcome traveler."));

        assert_eq!(chat[2]["is_user"], json!(true));
        assert_eq!(chat[2]["name"], json!("Hero"));
        assert_eq!(chat[2]["mes"], json!("Hello Elena!"));

        assert_eq!(chat[3]["is_user"], json!(false));
        assert_eq!(chat[3]["name"], json!("Elena"));
        assert_eq!(chat[3]["mes"], json!("Nice to meet you."));

        let missing_actions = json!({
            "savedsettings": { "chatname": "Hero", "chatopponent": "Elena" }
        });
        assert!(matches!(
            import_chat_payloads_from_json(&missing_actions, "U", "C"),
            Err(DomainError::InvalidData(_))
        ));
    }

    #[test]
    fn import_risu_maps_names_roles_and_timestamps_with_fallback_and_rejects_unsupported() {
        let payload = json!({
            "type": "risuChat",
            "data": {
                "message": [
                    {
                        "role": "user",
                        "name": "ExplicitUser",
                        "time": 1_700_000_000_000i64,
                        "data": "First"
                    },
                    {
                        "role": "char",
                        "time": i64::MAX,
                        "data": "Overflow timestamp"
                    },
                    {
                        "role": "user",
                        "data": "Missing time and name"
                    }
                ]
            }
        });

        let imported = import_chat_payloads_from_json(&payload, "DefaultUser", "DefaultChar")
            .expect("risu payload should import");
        assert_eq!(imported.len(), 1);
        let chat = &imported[0];
        assert_eq!(chat.len(), 4);

        assert_eq!(chat[1]["is_user"], json!(true));
        assert_eq!(chat[1]["name"], json!("ExplicitUser"));
        assert_eq!(chat[1]["mes"], json!("First"));
        assert_eq!(chat[1]["send_date"], json!("2023-11-14T22:13:20+00:00"));

        assert_eq!(chat[2]["is_user"], json!(false));
        assert_eq!(chat[2]["name"], json!("DefaultChar"));
        assert_eq!(chat[2]["mes"], json!("Overflow timestamp"));
        let fallback_dt_1 = chat[2]["send_date"]
            .as_str()
            .expect("fallback send_date string");
        DateTime::parse_from_rfc3339(fallback_dt_1).expect("overflow time falls back to RFC3339");

        assert_eq!(chat[3]["is_user"], json!(true));
        assert_eq!(chat[3]["name"], json!("DefaultUser"));
        let fallback_dt_2 = chat[3]["send_date"]
            .as_str()
            .expect("missing time send_date string");
        DateTime::parse_from_rfc3339(fallback_dt_2).expect("missing time falls back to RFC3339");

        // Malformed Risu payload and unsupported JSON payloads fail fast.
        let bad_risu = json!({ "type": "risuChat", "data": {} });
        assert!(matches!(
            import_chat_payloads_from_json(&bad_risu, "U", "C"),
            Err(DomainError::InvalidData(_))
        ));
        for unsupported in [
            json!({}),
            json!({"type": "unknown"}),
            json!({"foo": [1, 2]}),
        ] {
            assert!(matches!(
                import_chat_payloads_from_json(&unsupported, "U", "C"),
                Err(DomainError::InvalidData(_))
            ));
        }
    }
}
