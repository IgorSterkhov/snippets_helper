use crate::db::{
    models::{Note, NoteFolder},
    queries, DbState,
};
use tauri::State;
use crate::agent::{AgentError, RecordKind, ui};

// ── Note Folders ────────────────────────────────────────────

#[tauri::command]
pub fn list_note_folders(state: State<DbState>) -> Result<Vec<NoteFolder>, String> {
    let conn = state.lock_recover();
    queries::list_note_folders(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_note_folder(
    state: State<DbState>,
    name: String,
    sort_order: i32,
    parent_id: Option<i64>,
) -> Result<NoteFolder, String> {
    let conn = state.lock_recover();
    queries::create_note_folder(&conn, &name, sort_order, parent_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_note_folder(
    state: State<DbState>,
    id: i64,
    name: String,
    sort_order: i32,
    parent_id: Option<i64>,
) -> Result<(), String> {
    let conn = state.lock_recover();
    queries::update_note_folder(&conn, id, &name, sort_order, parent_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn move_note_folder(
    state: State<DbState>,
    id: i64,
    parent_id: Option<i64>,
    before_id: Option<i64>,
) -> Result<(), String> {
    let conn = state.lock_recover();
    queries::move_note_folder(&conn, id, parent_id, before_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_note_folder(state: State<DbState>, id: i64) -> Result<(), String> {
    let mut conn = state.lock_recover();
    ui::write(&mut conn,&[],|tx|queries::delete_note_folder(tx,id)
        .map_err(|msg|AgentError::new("folder",&msg))).map(|_|()).map_err(|e|e.message)
}

// ── Notes ───────────────────────────────────────────────────

#[tauri::command]
pub fn list_notes(state: State<DbState>, folder_id: i64) -> Result<Vec<Note>, String> {
    let conn = state.lock_recover();
    queries::list_notes(&conn, folder_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_note(
    state: State<DbState>,
    folder_id: i64,
    title: String,
    content: String,
) -> Result<ui::Created<Note>, AgentError> {
    let mut conn = state.lock_recover();
    ui::create(&mut conn, RecordKind::Note, |tx| queries::create_note(tx, folder_id, &title, &content), |model|model.id)
}

#[tauri::command]
pub fn update_note(
    state: State<DbState>,
    id: i64,
    title: String,
    content: String,
    is_pinned: bool,
    expected_revision: Option<String>,
) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::commit(&mut conn,RecordKind::Note,id,expected_revision,|tx| queries::update_note(tx,id,&title,&content,is_pinned))
}

#[tauri::command]
pub fn reorder_pinned_notes(state: State<DbState>, ids: Vec<i64>, expected_revisions:Option<Vec<ui::ExpectedRevision>>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::reordered(&mut conn,RecordKind::Note,&ids,expected_revisions,|tx|queries::reorder_pinned_notes(tx,&ids))
}

#[tauri::command]
pub fn delete_note(state: State<DbState>, id: i64, expected_revision:Option<String>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::commit(&mut conn,RecordKind::Note,id,expected_revision,|tx|queries::delete_note(tx,id))
}
