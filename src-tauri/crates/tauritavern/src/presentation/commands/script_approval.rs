use tauri::WebviewWindow;
use tt_domain::models::script::{ScriptKey, ScriptRecord, ScriptScopeKind};

use crate::presentation::commands::access_consent::{ConsentCopy, ask, localized};
use crate::presentation::errors::CommandError;

const MAX_DIALOG_FIELD_CHARS: usize = 120;

/// Validates the authoritative backend [`ScriptRecord`] against the caller's `(key, expected_sha256)`
/// BEFORE presenting a native OS confirmation dialog to the user.
pub(super) fn verify_script_approval_target(
    record: Option<ScriptRecord>,
    key: &ScriptKey,
    expected_sha256: &str,
) -> Result<(ScriptRecord, String), CommandError> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.is_empty() {
        return Err(CommandError::BadRequest(
            "expected_sha256 must not be empty when approving a script".to_string(),
        ));
    }

    let record = record.ok_or_else(|| {
        CommandError::NotFound(format!(
            "Script `{}` not found",
            key.canonical_instance_key()
        ))
    })?;

    if record.is_folder {
        return Err(CommandError::BadRequest(format!(
            "Cannot approve script folder `{}`",
            key.canonical_instance_key()
        )));
    }

    if record.content_sha256 != expected {
        return Err(CommandError::BadRequest(format!(
            "Script `{}` source digest changed (expected `{expected}`, current `{}`); re-review before approving",
            key.canonical_instance_key(),
            record.content_sha256
        )));
    }

    Ok((record, expected))
}

/// Requests explicit native OS confirmation (`tauri_plugin_dialog`) before persisting a
/// script SHA-256 execution approval. Returns [`CommandError::Cancelled`] when declined.
pub(super) async fn ensure_script_approval_consent(
    window: &WebviewWindow,
    locale: &str,
    record: &ScriptRecord,
) -> Result<(), CommandError> {
    let copy = localized(locale, &ZH_HANS, &ZH_HANT, &EN);
    let subject = format_approval_subject(record);
    if ask(window, Some(&subject), copy).await? {
        Ok(())
    } else {
        Err(CommandError::Cancelled(
            "Script approval cancelled by user".to_string(),
        ))
    }
}

fn sanitize_dialog_field(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(MAX_DIALOG_FIELD_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn format_approval_subject(record: &ScriptRecord) -> String {
    let id = sanitize_dialog_field(&record.id);
    let name = sanitize_dialog_field(&record.name);
    let display_name = if name.is_empty() || name == id {
        id
    } else {
        format!("{name} ({id})")
    };
    let scope = match record.scope_kind {
        ScriptScopeKind::Global => "global".to_string(),
        ScriptScopeKind::Preset | ScriptScopeKind::Character => {
            let owner = sanitize_dialog_field(&record.owner_id);
            if owner.is_empty() {
                record.scope_kind.as_db_str().to_string()
            } else {
                format!("{} / {}", record.scope_kind.as_db_str(), owner)
            }
        }
    };
    format!(
        "{display_name}\nScope: {scope}\nSHA-256: {}",
        record.content_sha256
    )
}

static ZH_HANS: ConsentCopy = ConsentCopy {
    title: "允许运行此脚本？",
    subject_label: "脚本：",
    warning: "授权后，该脚本将在当前内容哈希（SHA-256）不变时以同源受信任模式自动运行，可读写宿主页面、聊天内容、应用设置、变量与世界书，并代表你发送请求。第三方角色卡、预设或前端脚本都可能发起此请求；仅在完全信任该脚本来源时继续。",
    http_warning: None,
    confirm: "授权运行",
    cancel: "取消",
};

static ZH_HANT: ConsentCopy = ConsentCopy {
    title: "允許執行此腳本？",
    subject_label: "腳本：",
    warning: "授權後，該腳本將在目前內容雜湊（SHA-256）不變時以同源受信任模式自動執行，可讀寫宿主頁面、聊天內容、應用程式設定、變數與世界書，並代表你發送請求。第三方角色卡、預設或前端腳本都可能發起此請求；僅在完全信任該腳本來源時繼續。",
    http_warning: None,
    confirm: "授權執行",
    cancel: "取消",
};

static EN: ConsentCopy = ConsentCopy {
    title: "Approve this script to run?",
    subject_label: "Script:",
    warning: "Once approved, this script will execute automatically in same-origin trusted mode while its SHA-256 digest matches. It can read and modify the host page, chats, settings, variables, and lorebooks, and send requests on your behalf. Third-party character cards, presets, or frontend code can trigger this request; continue only if you fully trust this script.",
    http_warning: None,
    confirm: "Approve & Run",
    cancel: "Cancel",
};

#[cfg(test)]
mod tests {
    use serde_json::Map;
    use tt_domain::models::script::{
        ScriptExportPolicy, ScriptKey, ScriptRecord, ScriptScopeKind, compute_script_sha256,
    };

    use super::{EN, ZH_HANS, ZH_HANT, format_approval_subject, verify_script_approval_target};
    use crate::presentation::errors::CommandError;

    fn sample_record(name: &str, owner: &str, content: &str, is_folder: bool) -> ScriptRecord {
        ScriptRecord {
            id: "script-1".to_string(),
            scope_kind: ScriptScopeKind::Character,
            owner_id: owner.to_string(),
            parent_id: None,
            is_folder,
            name: name.to_string(),
            enabled: true,
            effective_enabled: true,
            content: content.to_string(),
            content_sha256: compute_script_sha256(content),
            approved_sha256: None,
            info: String::new(),
            button_enabled: true,
            buttons: Vec::new(),
            data: Map::new(),
            export_with: ScriptExportPolicy::default(),
            display_order: 0,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn verify_rejects_empty_hash_missing_folder_and_digest_mismatch() {
        let key = ScriptKey::new(ScriptScopeKind::Character, "Alice", "script-1").unwrap();
        let rec = sample_record("HUD", "Alice", "console.log('ok')", false);

        assert!(matches!(
            verify_script_approval_target(Some(rec.clone()), &key, "   "),
            Err(CommandError::BadRequest(_))
        ));
        assert!(matches!(
            verify_script_approval_target(None, &key, &rec.content_sha256),
            Err(CommandError::NotFound(_))
        ));
        let folder = sample_record("Folder", "Alice", "", true);
        assert!(matches!(
            verify_script_approval_target(Some(folder), &key, &compute_script_sha256("")),
            Err(CommandError::BadRequest(_))
        ));
        assert!(matches!(
            verify_script_approval_target(Some(rec.clone()), &key, "deadbeef"),
            Err(CommandError::BadRequest(_))
        ));

        let (verified, normalized_sha) = verify_script_approval_target(
            Some(rec.clone()),
            &key,
            &rec.content_sha256.to_ascii_uppercase(),
        )
        .expect("matching digest passes pre-dialog verification");
        assert_eq!(verified.id, "script-1");
        assert_eq!(normalized_sha, rec.content_sha256);
    }

    #[test]
    fn format_subject_sanitizes_control_chars_and_includes_authoritative_metadata() {
        let rec = sample_record(
            "Safe\n\nFake Warning\r\tLine",
            "Alice\nSpoof",
            "console.log(1)",
            false,
        );
        let subject = format_approval_subject(&rec);
        assert!(subject.contains("Safe Fake Warning Line (script-1)"));
        assert!(subject.contains("Scope: character / Alice Spoof"));
        assert!(subject.contains(&format!("SHA-256: {}", rec.content_sha256)));
        assert_eq!(subject.lines().count(), 3);
    }

    #[test]
    fn consent_warnings_disclose_same_origin_trusted_host_access() {
        assert!(ZH_HANS.warning.contains("同源受信任模式"));
        assert!(ZH_HANS.warning.contains("宿主页面"));
        assert!(ZH_HANT.warning.contains("同源受信任模式"));
        assert!(ZH_HANT.warning.contains("宿主頁面"));
        assert!(EN.warning.contains("same-origin trusted mode"));
        assert!(EN.warning.contains("host page"));
    }
}
