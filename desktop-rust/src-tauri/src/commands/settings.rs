use tauri::State;
use crate::db::{DbState, queries};
use crate::sync::coordinator::{self, Mode};

#[tauri::command]
pub fn get_setting(state: State<DbState>, key: String) -> Result<Option<String>, String> {
    let conn = state.lock_recover();
    let computer_id = hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    queries::get_setting(&conn, &computer_id, &key).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_setting(state: State<DbState>, key: String, value: String) -> Result<(), String> {
    let conn = state.lock_recover();
    let computer_id = hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    queries::set_setting(&conn, &computer_id, &key, &value).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_always_on_top(window: tauri::WebviewWindow, enabled: bool) -> Result<(), String> {
    window.set_always_on_top(enabled).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn hide_and_sync(window: tauri::WebviewWindow, state: State<'_, DbState>) -> Result<(), String> {
    let _ = window.hide();

    // Try to sync in background -- don't block on errors
    let computer_id = hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    if let Err(e) = coordinator::request(&state.0, &computer_id, Mode::PushOnly).await {
        log::warn!("Tray sync did not complete: {e}");
    }
    Ok(())
}
