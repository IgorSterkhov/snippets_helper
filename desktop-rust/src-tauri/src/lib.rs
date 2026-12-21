use tauri::{Manager, WindowEvent};
use tauri::http::{Method, Response, StatusCode};

mod db;
mod agent;
mod commands;
mod handlers;
mod clipboard;
mod tray;
mod hotkey;
mod sync;
mod autostart;
mod whisper;
mod gemma;

fn write_log(msg: &str) {
    let log_path = dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("keyboard-helper")
        .join("crash.log");
    let _ = std::fs::write(&log_path, format!("{}\n", msg));
}

fn append_log(msg: &str) {
    use std::io::Write;
    let log_path = dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("keyboard-helper")
        .join("crash.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
        let ts = chrono::Utc::now().to_rfc3339();
        let _ = writeln!(f, "{} {}", ts, msg);
    }
}

pub fn run() {
    // Install a panic hook so we capture *where* a panic happened. Without
    // this the only evidence is "poisoned lock" when the next operation
    // tries to acquire the Mutex — no stack, no message.
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "?".to_string());
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| {
                info.payload().downcast_ref::<String>().cloned()
            })
            .unwrap_or_else(|| "<no message>".to_string());
        let line = format!("[panic] at {}: {}", loc, msg);
        eprintln!("{}", line);
        append_log(&line);
    }));

    let db = match db::init_db() {
        Ok(db) => db,
        Err(e) => {
            write_log(&format!("Failed to initialize database: {}", e));
            return;
        }
    };

    let mcp_runtime = agent::runtime::Runtime::new(std::sync::Arc::new(db.clone()), db::mcp_runtime_dir());
    tauri::Builder::default()
        .manage(db)
        .manage(mcp_runtime)
        .manage(commands::clickhouse_docs::ClickHouseDocUpdateProgressState::default())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .register_uri_scheme_protocol("khmcp", |ctx, req| {
            if ctx.webview_label() == commands::agent::LABEL
                && req.method() == Method::GET
                && req.uri().query().is_none()
            {
                if let Some((mime, bytes)) = commands::agent::asset(req.uri().path()) {
                    return Response::builder()
                        .status(StatusCode::OK)
                        .header("Content-Type", mime)
                        .header("Content-Security-Policy", commands::agent::POLICY)
                        .header("Cache-Control", "no-store")
                        .header("X-Content-Type-Options", "nosniff")
                        .header("X-Frame-Options", "DENY")
                        .header("Referrer-Policy", "no-referrer")
                        .body(bytes.to_vec()).unwrap();
                }
            }
            Response::builder().status(StatusCode::NOT_FOUND).body(Vec::new()).unwrap()
        })
        .register_uri_scheme_protocol("khapp", |ctx, req| {
            let app = ctx.app_handle();
            let uri = req.uri().to_string();
            let path = uri
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(&uri);
            let path = path.split_once('/').map(|(_, p)| p).unwrap_or("");
            let path = path.split('?').next().unwrap_or(path);
            let path = path.split('#').next().unwrap_or(path);
            let path = if path.is_empty() { "index.html".to_string() } else { path.to_string() };
            if let Some((mime, bytes)) = commands::sync_comparison::asset(&path) {
                return Response::builder().status(StatusCode::OK)
                    .header("Content-Type", mime)
                    .header("Cache-Control","no-store")
                    .header("Content-Security-Policy",commands::sync_comparison::POLICY)
                    .header("X-Content-Type-Options","nosniff")
                    .body(bytes.to_vec()).unwrap();
            }

            if commands::agent::reserved_asset(&path) {
                return Response::builder().status(StatusCode::NOT_FOUND).body(Vec::new()).unwrap();
            }

            if let Some(dir) = commands::ota::override_frontend_dir(app) {
                let candidate = dir.join(&path);
                if candidate.exists() && candidate.is_file() {
                    if let Ok(bytes) = std::fs::read(&candidate) {
                        let mime = mime_for(&path);
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header("Content-Type", mime)
                            .header("Access-Control-Allow-Origin", "*")
                            .header("Cache-Control", "no-store, no-cache, must-revalidate, max-age=0")
                            .header("Pragma", "no-cache")
                            .header("Expires", "0")
                            .body(bytes)
                            .unwrap();
                    }
                }
            }

            // Fallback to bundled
            if let Some(asset) = app.asset_resolver().get(path.clone()) {
                let mime = if asset.mime_type.is_empty() { mime_for(&path).to_string() } else { asset.mime_type };
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", mime)
                    .header("Access-Control-Allow-Origin", "*")
                    .header("Cache-Control", "no-store, no-cache, must-revalidate, max-age=0")
                    .header("Pragma", "no-cache")
                    .header("Expires", "0")
                    .body(asset.bytes)
                    .unwrap();
            }

            Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(format!("Not found: {}", path).into_bytes())
                .unwrap()
        })
        .invoke_handler(commands::agent::restrict(commands::sync_comparison::restrict(tauri::generate_handler![
            commands::content::get_content_snapshot,
            commands::agent::open_mcp_settings,
            commands::agent::agent_get_settings,
            commands::agent::agent_set_settings,
            commands::agent::agent_rotate_credential,
            commands::agent::agent_rotate_write_credential,
            commands::agent::agent_revoke_credential,
            commands::agent::agent_list_operations,
            commands::agent::agent_get_operation,
            commands::agent::agent_mark_seen,
            commands::agent::agent_unread_count,
            commands::agent::agent_undo_operation,
            commands::agent::agent_undo_record,
            commands::settings::get_setting,
            commands::settings::set_setting,
            commands::settings::set_always_on_top,
            commands::settings::hide_and_sync,
            commands::shortcuts::list_shortcuts,
            commands::shortcuts::search_shortcuts,
            commands::shortcuts::create_shortcut,
            commands::shortcuts::update_shortcut,
            commands::shortcuts::set_shortcut_pinned,
            commands::shortcuts::reorder_pinned_shortcuts,
            commands::shortcuts::delete_shortcut,
            commands::shortcuts::list_snippet_tags,
            commands::shortcuts::create_snippet_tag,
            commands::shortcuts::update_snippet_tag,
            commands::shortcuts::delete_snippet_tag,
            commands::shortcuts::filter_shortcuts,
            commands::shortcuts::open_link_window,
            commands::module_windows::open_module_window,
            commands::module_windows::open_module_object_window,
            commands::shortcuts::list_obsidian_vaults,
            commands::shortcuts::list_obsidian_folders,
            commands::shortcuts::list_obsidian_files,
            commands::shortcuts::create_obsidian_note,
            commands::shortcuts::read_obsidian_note,
            commands::shortcuts::link_obsidian_note,
            clipboard::copy_to_clipboard,
            clipboard::open_url,
            clipboard::read_clipboard,
            commands::sync_cmd::trigger_sync,
            commands::sync_comparison::open_sync_comparison,
            commands::sync_comparison::read_sync_comparison,
            commands::sync_comparison::fetch_sync_comparison,
            commands::sync_comparison::accept_sync_comparison,
            commands::sync_comparison::restore_sync_comparison,
            commands::sync_cmd::register_sync,
            commands::sync_cmd::check_sync_health,
            commands::sync_cmd::check_for_update,
            commands::sync_cmd::debug_sync,
            commands::sync_cmd::force_full_sync,
            commands::share_links::get_share_link,
            commands::share_links::create_share_link,
            commands::share_links::revoke_share_link,
            commands::share_links::get_telegraph_page,
            commands::share_links::publish_telegraph_page,
            commands::admin::get_admin_me,
            commands::admin::list_admin_users,
            commands::admin::update_admin_user_limits,
            commands::ai::ai_chat,
            commands::ai::get_ai_provider_settings,
            commands::ai::save_ai_provider_settings,
            commands::ai::clear_ai_provider_settings,
            commands::ai::get_ai_provider_balance,
            commands::ai::get_ai_agent_settings,
            commands::ai::save_ai_agent_settings,
            commands::ai::get_ai_capabilities,
            commands::ai::preview_ai_prompt,
            commands::ai::save_ai_telegram_bot_settings,
            commands::ai::clear_ai_telegram_bot_settings,
            commands::ai::get_ai_telegram_status,
            commands::ai::poll_ai_telegram_once,
            commands::ai::unbind_ai_telegram_chat,
            commands::media::pick_media_file,
            commands::media::pick_html_file,
            commands::media::start_media_upload,
            commands::media::start_html_upload,
            commands::media::start_media_clipboard_upload,
            commands::media::cancel_media_upload,
            commands::media::get_media_job,
            commands::media::get_media_preview_data_url,
            commands::media::delete_media_asset,
            commands::media::select_media_variant,
            commands::micro_picker::open_snippet_micro_picker,
            commands::micro_picker::close_snippet_micro_picker,
            commands::micro_picker::insert_snippet_micro_picker_text,
            commands::launchpad::open_launchpad,
            commands::launchpad::close_launchpad,
            commands::launchpad::resize_launchpad_window,
            commands::notes::list_note_folders,
            commands::notes::create_note_folder,
            commands::notes::update_note_folder,
            commands::notes::move_note_folder,
            commands::notes::delete_note_folder,
            commands::notes::list_notes,
            commands::notes::create_note,
            commands::notes::update_note,
            commands::notes::reorder_pinned_notes,
            commands::notes::delete_note,
            commands::sql_tools::parse_sql_tables,
            commands::sql_tools::format_sql,
            commands::sql_tools::obfuscate_sql,
            commands::sql_tools::analyze_ddl,
            commands::sql_tools::generate_macros,
            commands::sql_tools::list_analyzer_templates,
            commands::sql_tools::create_analyzer_template,
            commands::sql_tools::delete_analyzer_template,
            commands::sql_tools::list_macrosing_templates,
            commands::sql_tools::create_macrosing_template,
            commands::sql_tools::update_macrosing_template,
            commands::sql_tools::delete_macrosing_template,
            // Superset
            commands::superset::extract_superset_zip,
            commands::superset::validate_superset_report,
            commands::superset::parse_superset_sql,
            // Commits
            commands::commits::list_commit_history,
            commands::commits::create_commit_history,
            commands::commits::delete_commit_history,
            commands::commits::list_commit_tags,
            commands::commits::create_commit_tag,
            commands::commits::delete_commit_tag,
            // Exec
            commands::exec::list_exec_categories,
            commands::exec::create_exec_category,
            commands::exec::update_exec_category,
            commands::exec::delete_exec_category,
            commands::exec::list_exec_commands,
            commands::exec::create_exec_command,
            commands::exec::update_exec_command,
            commands::exec::delete_exec_command,
            commands::exec::move_exec_command,
            commands::exec::reorder_exec_commands,
            commands::exec::list_exec_command_counts,
            commands::exec::run_command,
            commands::exec::stop_command,
            commands::exec::list_wsl_distros,
            // Finance
            commands::finance::list_finance_plans,
            commands::finance::create_finance_plan,
            commands::finance::update_finance_plan,
            commands::finance::reorder_finance_plans,
            commands::finance::delete_finance_plan,
            commands::finance::list_finance_items,
            commands::finance::create_finance_item,
            commands::finance::update_finance_item,
            commands::finance::move_finance_item,
            commands::finance::delete_finance_item,
            commands::finance::list_finance_payments,
            commands::finance::upsert_finance_payment,
            commands::finance::move_finance_item_direct_payments,
            commands::finance::pick_finance_csv_file,
            commands::finance::preview_finance_bank_csv,
            commands::finance::import_finance_bank_csv,
            commands::finance::list_finance_transactions,
            commands::finance::list_finance_transaction_allocations,
            commands::finance::list_finance_mapping_rules,
            commands::finance::create_finance_mapping_rule,
            commands::finance::update_finance_mapping_rule,
            commands::finance::delete_finance_mapping_rule,
            commands::finance::apply_finance_mapping_rule,
            commands::finance::assign_finance_transaction,
            commands::finance::set_finance_transaction_rules_locked,
            // Help
            commands::help::get_changelog,
            // Repo Search
            commands::repo_search::list_repos,
            commands::repo_search::add_repo,
            commands::repo_search::remove_repo,
            commands::repo_search::update_repo,
            commands::repo_search::list_repo_groups,
            commands::repo_search::add_repo_group,
            commands::repo_search::update_repo_group,
            commands::repo_search::remove_repo_group,
            commands::repo_search::reorder_repo_groups,
            commands::repo_search::reorder_repos,
            commands::repo_search::search_filenames,
            commands::repo_search::search_content,
            commands::repo_search::search_git_history,
            commands::repo_search::get_file_context,
            commands::repo_search::open_in_editor,
            commands::repo_search::read_full_file,
            commands::repo_search::repo_search_file_history,
            commands::repo_search::repo_search_file_diff,
            commands::repo_search::repo_search_status,
            commands::repo_search::repo_search_pull_main,
            commands::repo_search::repo_search_reset_hard,
            commands::repo_search::repo_search_commit_diff,
            // ClickHouse Docs
            commands::clickhouse_docs::list_clickhouse_doc_tree,
            commands::clickhouse_docs::get_clickhouse_doc_page,
            commands::clickhouse_docs::get_clickhouse_doc_section,
            commands::clickhouse_docs::search_clickhouse_docs,
            commands::clickhouse_docs::update_clickhouse_docs,
            commands::clickhouse_docs::get_clickhouse_doc_update_progress,
            commands::clickhouse_docs::list_clickhouse_doc_update_runs,
            commands::clickhouse_docs::list_clickhouse_doc_changes,
            // VPS
            commands::vps::list_vps_servers,
            commands::vps::add_vps_server,
            commands::vps::update_vps_server,
            commands::vps::remove_vps_server,
            commands::vps::move_vps_server,
            commands::vps::import_vps_ssh_config_servers,
            commands::vps::vps_get_stats,
            commands::vps::vps_get_detailed_analysis,
            commands::vps::vps_test_connection,
            commands::vps::list_vps_environments,
            commands::vps::add_vps_environment,
            commands::vps::rename_vps_environment,
            commands::vps::remove_vps_environment,
            commands::vps::reorder_vps_environments,
            // Autostart
            autostart::set_autostart,
            autostart::get_autostart,
            // OTA (frontend)
            commands::ota::get_frontend_version,
            commands::ota::check_frontend_update,
            commands::ota::download_frontend_update,
            commands::ota::apply_frontend_update,
            commands::ota::clear_frontend_browsing_data,
            commands::ota::revert_frontend,
            commands::ota::drop_frontend_override,
            commands::ota::confirm_frontend_boot,
            // Tasks
            commands::tasks::list_task_categories,
            commands::tasks::create_task_category,
            commands::tasks::update_task_category,
            commands::tasks::delete_task_category,
            commands::tasks::reorder_task_categories,
            commands::tasks::list_task_statuses,
            commands::tasks::create_task_status,
            commands::tasks::update_task_status,
            commands::tasks::delete_task_status,
            commands::tasks::reorder_task_statuses,
            commands::tasks::list_tasks,
            commands::tasks::list_pinned_tasks,
            commands::tasks::create_task,
            commands::tasks::update_task,
            commands::tasks::reorder_tasks,
            commands::tasks::delete_task,
            commands::tasks::list_task_checkboxes,
            commands::tasks::create_task_checkbox,
            commands::tasks::update_task_checkbox,
            commands::tasks::reorder_task_checkboxes,
            commands::tasks::delete_task_checkbox,
            commands::tasks::list_task_links,
            commands::tasks::create_task_link,
            commands::tasks::update_task_link,
            commands::tasks::reorder_task_links,
            commands::tasks::delete_task_link,
            // Whisper
            commands::whisper::whisper_list_catalog,
            commands::whisper::whisper_list_models,
            commands::whisper::whisper_install_model,
            commands::whisper::whisper_delete_model,
            commands::whisper::whisper_set_default_model,
            commands::whisper::whisper_start_recording,
            commands::whisper::whisper_stop_recording,
            commands::whisper::whisper_cancel_recording,
            commands::whisper::whisper_stop_active,
            commands::whisper::whisper_cancel_active,
            commands::whisper::whisper_status,
            commands::whisper::whisper_live_start,
            commands::whisper::whisper_live_stop,
            commands::whisper::whisper_live_cancel,
            commands::whisper::whisper_live_status,
            commands::whisper::whisper_unload_now,
            commands::whisper::whisper_inject_text,
            commands::whisper::whisper_get_history,
            commands::whisper::whisper_delete_history,
            commands::whisper::whisper_set_postprocessed,
            commands::whisper::whisper_list_mics,
            commands::whisper::whisper_gpu_info,
            commands::whisper::whisper_detect_whisper_bin,
            // Gemma post-processing
            commands::gemma::gemma_list_catalog,
            commands::gemma::gemma_list_models,
            commands::gemma::gemma_install_model,
            commands::gemma::gemma_delete_model,
            commands::gemma::gemma_set_default_model,
            commands::gemma::gemma_postprocess,
            commands::gemma::gemma_unload_now,
        ])))
        .setup(|app| {
            agent::dispatch::install(app.handle());
            let mcp_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let runtime = mcp_app.state::<agent::runtime::Runtime>();
                match runtime.reconcile().await {
                    Ok(status) if status.endpoint_error.is_none() => {},
                    _ => log::warn!("Local MCP endpoint could not be started"),
                }
            });
            let svc = crate::whisper::service::WhisperService::new(app.handle().clone());
            app.manage(svc);
            let dsvc = crate::whisper::deepgram::DeepgramLiveService::new(app.handle().clone());
            app.manage(dsvc);
            let ysvc =
                crate::whisper::yandex::YandexSpeechKitLiveService::new(app.handle().clone());
            app.manage(ysvc);
            let gsvc = crate::gemma::service::GemmaService::new(app.handle().clone());
            app.manage(gsvc);

            tray::create_tray(app)?;

            // Read hotkey mode from settings
            let db = app.state::<db::DbState>();
            let conn = db.lock_recover();
            let computer_id = hostname::get()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let hotkey_mode = db::queries::get_setting(&conn, &computer_id, "hotkey")
                .ok()
                .flatten()
                .unwrap_or_else(|| "alt_space".to_string());

            // Apply always_on_top setting
            if let Some(window) = app.get_webview_window("main") {
                let aot = db::queries::get_setting(&conn, &computer_id, "always_on_top")
                    .ok().flatten().unwrap_or_else(|| "1".to_string());
                let _ = window.set_always_on_top(aot == "1");
            }

            drop(conn);

            // Debug escape hatch: force the window visible on startup.
            // Useful for headless / CI screenshot tests and for users who
            // can't trigger the global hotkey in their environment.
            if std::env::var("KH_FORCE_SHOW").is_ok() {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }

            // If the previous session applied a frontend update that never
            // confirmed a successful boot, roll back before the new JS has
            // a chance to break things again.
            commands::ota::spawn_boot_watchdog(app.handle().clone());

            match hotkey_mode.as_str() {
                "double_shift" | "double_ctrl" => {
                    hotkey::polling::start_polling(app.handle().clone(), &hotkey_mode)
                        .map_err(|e| Box::<dyn std::error::Error>::from(e))?;
                }
                _ => {
                    hotkey::native::register_hotkey(app)?;
                }
            }

            // Whisper global hotkey — registered separately from the main-
            // window toggle. User-configurable via `whisper.hotkey` setting
            // (default Ctrl+Alt+Insert). Fires on Pressed; handler toggles
            // start/stop based on current service state. If the user assigns
            // the same shortcut to Launchpad, Launchpad wins so the recovery
            // panel stays reachable.
            {
                use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
                let db_state = app.state::<db::DbState>();
                let conn = db_state.lock_recover();
                let stored_whisper_hotkey =
                    db::queries::get_setting(&conn, &computer_id, "whisper.hotkey")
                        .ok()
                        .flatten();
                let launchpad_hotkey = db::queries::get_setting(
                    &conn,
                    &computer_id,
                    "launchpad.hotkey",
                )
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| commands::launchpad::default_hotkey().to_string());
                let whisper_hotkey = commands::whisper::resolve_hotkey_for_registration(
                    stored_whisper_hotkey.as_deref(),
                    &launchpad_hotkey,
                );
                if stored_whisper_hotkey.as_deref().map(str::trim) != Some(whisper_hotkey.as_str())
                {
                    let _ = db::queries::set_setting(
                        &conn,
                        &computer_id,
                        "whisper.hotkey",
                        &whisper_hotkey,
                    );
                }
                drop(conn);

                if whisper_hotkey.eq_ignore_ascii_case(&launchpad_hotkey) {
                    write_log(&format!(
                        "whisper global hotkey '{}' skipped: Launchpad uses the same shortcut",
                        whisper_hotkey
                    ));
                } else {
                    let register_result = app.global_shortcut().on_shortcut(
                        whisper_hotkey.as_str(),
                        move |app, _shortcut, event| {
                            if event.state() == ShortcutState::Pressed {
                                let app_clone = app.clone();
                                tauri::async_runtime::spawn(async move {
                                    commands::whisper::hotkey_toggle(app_clone).await;
                                });
                            }
                        },
                    );
                    if let Err(e) = register_result {
                        // Don't fail app startup — just log. User may have a
                        // conflicting hotkey or an unparseable string.
                        write_log(&format!(
                            "whisper global hotkey '{}' registration failed: {}",
                            whisper_hotkey, e
                        ));
                    }
                }
            }

            // Code snippet micro picker. Keep registration non-fatal: users may
            // already have Ctrl+Alt+K owned by an IDE or OS-level tool.
            {
                use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
                let db_state = app.state::<db::DbState>();
                let conn = db_state.lock_recover();
                let picker_hotkey = db::queries::get_setting(
                    &conn,
                    &computer_id,
                    "snippets.micro_picker_hotkey",
                )
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| commands::micro_picker::default_hotkey().to_string());
                drop(conn);
                let register_result = app.global_shortcut().on_shortcut(
                    picker_hotkey.as_str(),
                    move |app, _shortcut, event| {
                        if event.state() == ShortcutState::Pressed {
                            let app_clone = app.clone();
                            tauri::async_runtime::spawn(async move {
                                if let Err(err) =
                                    commands::micro_picker::open_snippet_micro_picker(app_clone)
                                        .await
                                {
                                    append_log(&format!(
                                        "snippet micro picker hotkey failed: {}",
                                        err
                                    ));
                                }
                            });
                        }
                    },
                );
                if let Err(e) = register_result {
                    append_log(&format!(
                        "snippet micro picker hotkey '{}' registration failed: {}",
                        picker_hotkey, e
                    ));
                }
            }

            // Desktop micro Launchpad. Keep registration non-fatal because the
            // user may already have the configured shortcut registered by the
            // OS or another app.
            {
                use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
                let db_state = app.state::<db::DbState>();
                let conn = db_state.lock_recover();
                let launchpad_hotkey = db::queries::get_setting(
                    &conn,
                    &computer_id,
                    "launchpad.hotkey",
                )
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| commands::launchpad::default_hotkey().to_string());
                drop(conn);
                let register_result = app.global_shortcut().on_shortcut(
                    launchpad_hotkey.as_str(),
                    move |app, _shortcut, event| {
                        if event.state() == ShortcutState::Pressed {
                            let app_clone = app.clone();
                            tauri::async_runtime::spawn(async move {
                                if let Err(err) =
                                    commands::launchpad::open_launchpad(app_clone).await
                                {
                                    append_log(&format!("launchpad hotkey failed: {}", err));
                                }
                            });
                        }
                    },
                );
                if let Err(e) = register_result {
                    append_log(&format!(
                        "launchpad hotkey '{}' registration failed: {}",
                        launchpad_hotkey, e
                    ));
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                // Only hide to tray for the main window; let link windows close normally
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .build(tauri::generate_context!())
        .unwrap_or_else(|e| {
            write_log(&format!("Tauri build error: {}", e));
            std::process::exit(1);
        })
        .run(|app_handle, event| {
            // Kill the whisper-server sidecar on app exit. Without this the
            // child process outlives the main exe — Windows installer then
            // can't replace `whisper-server.exe` during auto-update because
            // the file is held open. Fires on both normal quit and
            // updater-triggered restart.
            if let tauri::RunEvent::Exit = event {
                if let Some(runtime) = app_handle.try_state::<agent::runtime::Runtime>() {
                    tauri::async_runtime::block_on(runtime.stop());
                }
                if let Some(svc) = app_handle.try_state::<crate::whisper::service::WhisperService>() {
                    tauri::async_runtime::block_on(async {
                        svc.unload_now().await;
                    });
                }
                // llama-server sidecar too — same reason (Windows installer
                // file-lock on auto-update).
                if let Some(gsvc) = app_handle.try_state::<crate::gemma::service::GemmaService>() {
                    gsvc.shutdown_blocking();
                }
            }
        });
}

fn mime_for(path: &str) -> &'static str {
    let lower = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match lower.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
