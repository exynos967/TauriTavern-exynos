use super::*;
use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_application::dto::agent_dto::AgentSaveProfileDto;

#[tokio::test]
async fn legacy_profiles_load_import_and_persist_without_changing_remaining_choices() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let library = SqliteLibrary::open(root).expect("open sqlite library");
    let repository = Arc::new(SqliteAgentProfileRepository::new(Arc::clone(&library)));
    let service = AgentProfileService::new(
        repository.clone(),
        Arc::new(TestPresetRepository::default()),
        Arc::new(SqliteAgentRepository::new(
            Arc::clone(&library),
            root.join("session-workspace"),
        )),
    );
    let registry = BuiltinAgentToolRegistry::all();

    for version in [1, 2, 3, 4] {
        let id = format!("legacy-{version}");
        let mut profile = service
            .load_profile(DEFAULT_AGENT_PROFILE_ID)
            .await
            .unwrap()
            .unwrap();
        profile.id = AgentProfileId::parse(&id).unwrap();
        profile.instructions.agent_system_prompt = Some("  My exact prompt.\nKeep it.  ".into());
        profile.delegation.can_delegate = false;
        profile.tools.allow = [
            "workspace.read_file",
            "workspace.write_file",
            "workspace.commit",
            "workspace.finish",
        ]
        .map(|name| format!("builtin:{name}"))
        .to_vec();
        profile.tools.deny = vec!["builtin:workspace.shell".into()];
        profile.tools.external_result_inline_char_limit = 12_345;
        profile.tools.tool_descriptions.insert(
            "builtin:workspace.read_file".into(),
            serde_json::from_value(json!({
                "description": "  Read the supplied file.  ",
                "properties": {"path": "  Keep this parameter guidance.  "}
            }))
            .unwrap(),
        );
        profile.skills.visible = vec!["lore".into()];
        profile.skills.deny = vec!["private".into()];
        let expected = serde_json::to_value(&profile).unwrap();
        let mut legacy = expected.clone();
        legacy["preset"]["mode"] = json!("none");
        legacy["tools"]["mcpResultInlineCharLimit"] = legacy["tools"]
            .as_object_mut()
            .unwrap()
            .remove("externalResultInlineCharLimit")
            .unwrap();
        legacy["schemaVersion"] = json!(version);
        legacy["tools"]["maxRounds"] = json!(80);
        legacy["tools"]["maxCallsPerRun"] = json!(80);
        legacy["tools"]["maxCallsPerTool"] = json!({"builtin:workspace.read_file": 7});
        if version < 4 {
            legacy["skills"]["maxReadCharsPerCall"] = json!(20_000);
            legacy["skills"]["maxReadCharsPerRun"] = json!(80_000);
            legacy["tools"]["allow"].as_array_mut().unwrap().extend([
                json!("builtin:skill.read"),
                json!("builtin:skill.run_script"),
                json!("builtin:agent.list"),
            ]);
            legacy["tools"]["deny"]
                .as_array_mut()
                .unwrap()
                .extend([json!("builtin:skill.search"), json!("builtin:agent.list")]);
            legacy["tools"]["maxCallsPerTool"]["builtin:skill.list"] = json!(1);
            legacy["tools"]["maxCallsPerTool"]["builtin:agent.list"] = json!(2);
            legacy["tools"]["toolDescriptions"]["builtin:skill.read"] =
                json!({"description": "Legacy read"});
            legacy["tools"]["toolDescriptions"]["builtin:agent.list"] =
                json!({"description": "Legacy discovery"});
        }
        if version < 3 {
            for key in ["allow", "deny"] {
                for value in legacy["tools"][key].as_array_mut().unwrap() {
                    *value = json!(value.as_str().unwrap().strip_prefix("builtin:").unwrap());
                }
            }
            let descriptions = legacy["tools"]["toolDescriptions"].as_object_mut().unwrap();
            *descriptions = std::mem::take(descriptions)
                .into_iter()
                .map(|(id, value)| (id.strip_prefix("builtin:").unwrap().to_string(), value))
                .collect();
        }
        let legacy_json = serde_json::to_string(&legacy).unwrap();
        let id_insert = id.clone();
        let raw_insert = legacy_json.clone();
        library
            .write_async(move |conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO agent_profiles (id, raw_json, updated_at_ms) VALUES (?1, ?2, 1)",
                    params![id_insert, raw_insert],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        let scan = repository.scan_profiles().await.unwrap();
        assert!(scan.issues.is_empty());
        assert!(
            scan.profiles
                .iter()
                .any(|profile| profile.id.as_str() == id)
        );

        let loaded = service.load_profile(&id).await.unwrap().unwrap();
        assert_eq!(serde_json::to_value(&loaded).unwrap(), expected);
        let id_read = id.clone();
        let saved_raw: String = library
            .read_async(move |conn| {
                conn.query_row(
                    "SELECT raw_json FROM agent_profiles WHERE id = ?1",
                    [&id_read],
                    |r| r.get(0),
                )
                .map_err(|e| DomainError::InternalError(e.to_string()))
            })
            .await
            .unwrap();
        let saved: Value = serde_json::from_str(&saved_raw).unwrap();
        assert_eq!(saved, expected);

        // Direct API saves and portable imports deserialize the same DTO.
        let imported: AgentSaveProfileDto =
            serde_json::from_value(json!({"profile": legacy})).unwrap();
        service
            .save_profile(imported.profile, registry.catalog())
            .await
            .unwrap();
        let id_read2 = id.clone();
        let saved_raw2: String = library
            .read_async(move |conn| {
                conn.query_row(
                    "SELECT raw_json FROM agent_profiles WHERE id = ?1",
                    [&id_read2],
                    |r| r.get(0),
                )
                .map_err(|e| DomainError::InternalError(e.to_string()))
            })
            .await
            .unwrap();
        let saved: Value = serde_json::from_str(&saved_raw2).unwrap();
        assert_eq!(saved, expected);

        if version == 4 {
            let sess_raw = legacy_json.clone();
            library
                .write_async(move |conn| {
                    conn.execute(
                        "INSERT OR REPLACE INTO agent_session_meta (key, raw_json, updated_at_ms) VALUES ('profile', ?1, 1)",
                        params![sess_raw],
                    )
                    .unwrap();
                    Ok(())
                })
                .await
                .unwrap();
            let loaded = service.load_session_profile().await.unwrap().unwrap();
            assert_eq!(serde_json::to_value(&loaded).unwrap(), expected);
            let saved_sess: String = library
                .read_async(|conn| {
                    conn.query_row(
                        "SELECT raw_json FROM agent_session_meta WHERE key = 'profile'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| DomainError::InternalError(e.to_string()))
                })
                .await
                .unwrap();
            let saved: Value = serde_json::from_str(&saved_sess).unwrap();
            assert_eq!(saved, expected);
        }

        let mut invalid_current = expected;
        invalid_current["skills"]["maxReadCharsPerCall"] = json!(20_000);
        assert!(
            serde_json::from_value::<AgentSaveProfileDto>(json!({"profile": invalid_current}))
                .is_err()
        );
    }
}
