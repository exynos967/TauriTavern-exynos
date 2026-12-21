pub fn invoke_handler() -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        super::window_layout_commands::get_window_snapshot,
        super::window_layout_commands::set_drawer_bar_items,
        super::window_layout_commands::capture_content_viewport,
        super::window_layout_commands::set_window_backdrop,
        // TriviumDB commands
        super::database_commands::database_handle,
        // Character commands
        super::character_commands::get_all_characters,
        super::character_commands::get_character,
        super::character_commands::create_character,
        super::character_commands::create_character_with_avatar,
        super::character_commands::update_character_card_data,
        super::character_commands::adopt_character_lorebook,
        super::character_commands::resolve_character_lorebook_adoption,
        super::character_commands::merge_character_card_data,
        super::character_commands::bulk_merge_character_card_data,
        super::character_commands::delete_character,
        super::character_commands::rename_character,
        super::character_commands::duplicate_character,
        super::character_commands::import_character,
        super::character_commands::replace_character,
        super::character_commands::export_character_content,
        super::character_commands::update_avatar,
        super::character_commands::get_character_chats_by_id,
        // Chat commands
        super::chat_commands::chat_history_generation_started,
        super::chat_commands::chat_history_generation_finished,
        super::chat_commands::rename_chat,
        super::chat_commands::delete_chat,
        super::chat_commands::search_chats,
        super::chat_commands::list_chat_summaries,
        super::chat_commands::list_recent_chat_summaries,
        super::chat_commands::list_chat_backup_catalog,
        super::chat_commands::list_chat_backups,
        super::chat_commands::open_chat_backup_download,
        super::byte_reader_commands::read_bytes,
        super::chat_swipe_commands::open_cold_chat,
        super::chat_swipe_commands::open_cold_swipe_record,
        super::chat_commands::restore_character_chat_backup,
        super::chat_commands::delete_chat_backup,
        super::chat_commands::open_chat_payload_jsonl,
        super::chat_commands::open_chat_payload_json,
        super::chat_commands::get_chat_payload_tail,
        super::chat_commands::get_chat_payload_before,
        super::chat_commands::get_chat_payload_before_pages,
        super::chat_commands::import_character_chats,
        // Group chat commands
        super::group_chat_commands::search_group_chats,
        super::group_chat_commands::list_group_chat_summaries,
        super::group_chat_commands::list_recent_group_chat_summaries,
        super::group_chat_commands::delete_group_chat,
        super::group_chat_commands::rename_group_chat,
        super::group_chat_commands::import_group_chat_payload,
        super::group_chat_commands::restore_group_chat_backup,
        // Chat API commands (unified target-addressed character/group APIs)
        super::chat_api_commands::chat_api_handle,
        // Unified branch/swipe ChatState commands
        super::chat_state_commands::chat_state_handle,
        // Extension store commands (global extension persistence)
        super::extension_store_commands::open_extension_store_entry,
        super::extension_store_commands::begin_extension_store_commit,
        super::extension_store_commands::append_extension_store_commit_chunk,
        super::extension_store_commands::finish_extension_store_commit,
        super::extension_store_commands::abort_extension_store_commit,
        super::extension_store_commands::rename_extension_store_key,
        super::extension_store_commands::delete_extension_store_entry,
        super::extension_store_commands::list_extension_store_keys,
        super::extension_store_commands::list_extension_store_tables,
        super::extension_store_commands::delete_extension_store_table,
        // Bootstrap commands
        super::bootstrap_commands::get_bootstrap_metadata,
        super::bootstrap_commands::backend_error_bridge_ready,
        super::bootstrap_commands::wait_for_backend_ready,
        // Safe mode commands
        super::safe_mode_commands::get_safe_mode_prompt,
        super::safe_mode_commands::dismiss_safe_mode_prompt,
        super::safe_mode_commands::request_safe_mode,
        // Settings commands
        super::settings_commands::get_tauritavern_settings,
        super::settings_commands::get_chat_backup_storage_stats,
        super::settings_commands::update_tauritavern_settings,
        super::settings_commands::set_keys_exposure,
        super::settings_commands::set_request_proxy,
        #[cfg(desktop)]
        super::runtime_paths_commands::get_runtime_paths,
        #[cfg(desktop)]
        super::runtime_paths_commands::pick_data_root,
        super::settings_commands::begin_settings_commit,
        super::settings_commands::append_settings_commit_chunk,
        super::settings_commands::finish_settings_commit,
        super::settings_commands::abort_settings_commit,
        super::settings_commands::get_sillytavern_settings,
        super::settings_commands::create_settings_snapshot,
        super::settings_commands::get_settings_snapshots,
        super::settings_commands::load_settings_snapshot,
        super::settings_commands::restore_settings_snapshot,
        // Dev logging commands
        super::dev_logging_commands::devlog_handle,
        // World info commands
        super::world_info_commands::list_world_info,
        super::world_info_commands::get_world_info,
        super::world_info_commands::open_world_info_json,
        super::world_info_commands::normalize_world_info_name,
        super::world_info_commands::begin_world_info_commit,
        super::world_info_commands::append_world_info_commit_chunk,
        super::world_info_commands::finish_world_info_commit,
        super::world_info_commands::abort_world_info_commit,
        super::world_info_commands::delete_world_info,
        super::world_info_commands::import_world_info,
        super::world_info_commands::world_info_engine_handle,
        super::world_info_commands::export_world_info_png,
        // Secret commands
        super::secret_commands::secret_handle,
        // Provider metadata commands
        super::provider_metadata_commands::get_openrouter_providers,
        super::provider_metadata_commands::get_openrouter_model_providers,
        super::provider_metadata_commands::get_openrouter_credits,
        super::provider_metadata_commands::exchange_openrouter_code,
        super::provider_metadata_commands::get_nanogpt_model_providers,
        super::provider_metadata_commands::get_nanogpt_credits,
        // LLM connection commands
        super::llm_connection_commands::llm_connection_handle,
        // MCP commands
        super::mcp_commands::mcp_handle,
        super::mcp_commands::mcp_network_handle,
        // Asset library commands
        super::asset_commands::get_assets_library,
        super::asset_commands::download_asset,
        super::asset_commands::delete_asset,
        super::asset_commands::get_character_assets,
        // Character expression sprite commands
        super::sprite_commands::list_sprites,
        super::sprite_commands::upload_sprite,
        super::sprite_commands::upload_sprite_pack,
        super::sprite_commands::delete_sprite,
        // Data archive commands
        super::data_archive_commands::import_data_archive_from_picker,
        super::data_archive_commands::start_export_data_archive,
        super::data_archive_commands::get_data_archive_job_status,
        super::data_archive_commands::cancel_data_archive_job,
        super::data_archive_commands::save_export_data_archive,
        super::data_archive_commands::export_user_backup_archive,
        // iOS file bridge commands
        // Extension commands
        super::extension_commands::get_extensions,
        // Sync commands (LAN sync, TT-Sync, automation, dataset catalog)
        super::sync_commands::sync_handle,
        super::sync_commands::sync_pairing_handle,
        // Upload staging commands
        super::file_transfer_commands::pick_import_files,
        #[cfg(target_os = "android")]
        super::file_transfer_commands::stage_shared_file,
        super::file_transfer_commands::deliver_staged_file,
        super::file_transfer_commands::download_remote_file,
        super::file_transfer_commands::deliver_remote_file,
        super::file_staging_commands::stage_file_begin,
        super::file_staging_commands::stage_file_chunk,
        super::file_staging_commands::stage_file_finish,
        super::file_staging_commands::stage_content_from_url,
        super::file_staging_commands::open_staged_file,
        super::file_staging_commands::stage_file_discard,
        // Chat payload commit commands
        super::chat_commit_commands::begin_chat_commit,
        super::chat_commit_commands::append_chat_commit_chunk,
        super::chat_commit_commands::finish_chat_commit,
        super::chat_commit_commands::abort_chat_commit,
        // File commands
        super::file_commands::user_file_handle,
        // Image commands
        super::image_commands::user_image_handle,
        // Avatar commands
        super::avatar_commands::get_avatars,
        super::avatar_commands::get_personas,
        super::avatar_commands::delete_avatar,
        super::avatar_commands::upload_avatar,
        // Group commands
        super::group_commands::group_handle,
        // Background commands
        super::background_commands::get_all_backgrounds,
        super::background_commands::get_all_background_metadata,
        super::background_commands::delete_background,
        super::background_commands::rename_background,
        super::background_commands::upload_background_from_path,
        super::image_metadata_commands::image_metadata_handle,
        // Theme commands
        super::theme_commands::save_theme,
        super::theme_commands::delete_theme,
        // Preset commands
        super::preset_commands::save_preset,
        super::preset_commands::delete_preset,
        super::preset_commands::restore_preset,
        // Quick reply commands
        super::quick_reply_commands::save_quick_reply_set,
        super::quick_reply_commands::delete_quick_reply_set,
        // Agent runtime commands
        super::agent_extension_tool_commands::register_agent_extension_tool,
        super::agent_extension_tool_commands::set_agent_extension_tool_enabled,
        super::agent_extension_tool_commands::resolve_agent_extension_tool_call,
        super::agent_extension_tool_commands::unregister_agent_extension_tool,
        super::agent_session_commands::agent_session_handle,
        super::agent_commands::agent_profile_handle,
        super::agent_commands::agent_run_handle,
        super::agent_commands::read_agent_workspace_bytes,
        super::agent_live_projection::open_agent_run_live_projection,
        super::agent_live_projection::stream_agent_run_live_projection,
        // Agent Skill commands
        super::skill_commands::download_skill_import_url,
        super::skill_commands::list_skills,
        super::skill_commands::list_skill_files,
        #[cfg(desktop)]
        super::skill_commands::pick_skill_import_directories,
        super::skill_commands::discover_skill_imports,
        super::skill_commands::discard_skill_import_archive,
        super::skill_commands::preview_skill_import,
        super::skill_commands::install_skill_import,
        super::skill_commands::read_skill_file,
        super::skill_commands::write_skill_file,
        super::skill_commands::export_skill,
        super::skill_commands::delete_skill,
        super::skill_commands::move_skill,
        super::skill_commands::retarget_skill_scope,
        // Chat completion commands
        super::chat_completion_commands::get_chat_completions_status,
        super::chat_completion_commands::generate_chat_completion,
        super::chat_completion_commands::start_chat_completion_stream,
        super::chat_completion_commands::preview_chat_completion_request,
        super::chat_completion_commands::compile_chat_context_preview,
        super::chat_completion_commands::compile_chat_context,
        // Native EJS prompt template & TavernHelper compatibility commands
        super::prompt_template_commands::prompt_template_handle,
        super::tavern_helper_commands::tavern_helper_handle,
        // Sandbox document protocol commands
        super::sandbox_commands::register_sandbox_document,
        super::sandbox_commands::revoke_sandbox_document,
        // Text completion commands
        super::text_completion_commands::get_text_completions_status,
        super::text_completion_commands::get_text_completions_props,
        super::text_completion_commands::generate_text_completion,
        super::text_completion_commands::start_text_completion_stream,
        super::text_completion_commands::encode_text_completion_tokens,
        super::text_completion_commands::download_ollama_model,
        // Generation commands shared by every API family
        super::generation_commands::get_generation_notification_state,
        super::generation_commands::read_generation_stream,
        super::generation_commands::close_generation_stream,
        super::generation_commands::cancel_generation,
        // SearXNG compatibility search
        super::searxng_search_commands::search_searxng,
        // CORS proxy compatibility
        super::cors_proxy_commands::send_cors_proxy_request,
        super::vector_commands::vector_handle,
        // Translate commands
        super::translate_commands::translate_text,
        // TTS commands
        super::tts_commands::tts_handle,
        // Tokenizer commands
        super::tokenizer_commands::count_openai_tokens_batch,
        super::tokenizer_commands::count_openai_token_prefixes,
        super::tokenizer_commands::count_text_tokens,
        super::tokenizer_commands::encode_tokens,
        super::tokenizer_commands::decode_tokens,
        super::tokenizer_commands::build_openai_logit_bias,
        // Update commands
        super::update_commands::check_for_update,
        // Bridge commands
        super::bridge::get_client_version,
        #[cfg(any(dev, debug_assertions))]
        super::bridge::read_dev_web_resource,
        super::resource_bridge_commands::read_frontend_template,
        super::resource_bridge_commands::read_frontend_extension_template,
        super::bridge::get_notification_permission_state,
        super::bridge::request_notification_permission,
        super::bridge::show_system_notification,
    ]
}
