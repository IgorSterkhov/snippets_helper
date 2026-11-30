use tauri::State;
use crate::agent::{AgentError, RecordKind, ui};

use crate::db::{
    models::{Task, TaskCategory, TaskCheckbox, TaskLink, TaskStatus},
    queries::{self, CheckboxReorderEntry, TaskFilter},
    DbState,
};

// ── Categories ───────────────────────────────────────────────

#[tauri::command]
pub fn list_task_categories(state: State<DbState>) -> Result<Vec<TaskCategory>, String> {
    let conn = state.lock_recover();
    queries::list_task_categories(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_task_category(
    state: State<DbState>,
    name: String,
    color: String,
) -> Result<TaskCategory, String> {
    let conn = state.lock_recover();
    queries::create_task_category(&conn, &name, &color).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_task_category(
    state: State<DbState>,
    id: i64,
    name: String,
    color: String,
) -> Result<(), String> {
    let conn = state.lock_recover();
    queries::update_task_category(&conn, id, &name, &color).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_task_category(state: State<DbState>, id: i64) -> Result<(), String> {
    let mut conn = state.lock_recover();
    ui::write(&mut conn,&[],|tx|queries::delete_task_category(tx,id)).map(|_|()).map_err(|e|e.message)
}

#[tauri::command]
pub fn reorder_task_categories(state: State<DbState>, ids: Vec<i64>) -> Result<(), String> {
    let conn = state.lock_recover();
    queries::reorder_task_categories(&conn, &ids).map_err(|e| e.to_string())
}

// ── Statuses ─────────────────────────────────────────────────

#[tauri::command]
pub fn list_task_statuses(state: State<DbState>) -> Result<Vec<TaskStatus>, String> {
    let conn = state.lock_recover();
    queries::list_task_statuses(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_task_status(
    state: State<DbState>,
    name: String,
    color: String,
) -> Result<TaskStatus, String> {
    let conn = state.lock_recover();
    queries::create_task_status(&conn, &name, &color).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_task_status(
    state: State<DbState>,
    id: i64,
    name: String,
    color: String,
) -> Result<(), String> {
    let conn = state.lock_recover();
    queries::update_task_status(&conn, id, &name, &color).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_task_status(state: State<DbState>, id: i64) -> Result<(), String> {
    let mut conn = state.lock_recover();
    ui::write(&mut conn,&[],|tx|queries::delete_task_status(tx,id)).map(|_|()).map_err(|e|e.message)
}

#[tauri::command]
pub fn reorder_task_statuses(state: State<DbState>, ids: Vec<i64>) -> Result<(), String> {
    let conn = state.lock_recover();
    queries::reorder_task_statuses(&conn, &ids).map_err(|e| e.to_string())
}

// ── Tasks ────────────────────────────────────────────────────

#[tauri::command]
pub fn list_tasks(
    state: State<DbState>,
    category: Option<String>,
    status: Option<String>,
) -> Result<Vec<Task>, String> {
    let conn = state.lock_recover();
    let cat = TaskFilter::from_opt_str(category.as_deref());
    let st = TaskFilter::from_opt_str(status.as_deref());
    queries::list_tasks(&conn, cat, st).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_pinned_tasks(state: State<DbState>) -> Result<Vec<Task>, String> {
    let conn = state.lock_recover();
    queries::list_pinned_tasks(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_task(
    state: State<DbState>,
    title: String,
    category_id: Option<i64>,
    status_id: Option<i64>,
) -> Result<ui::Created<Task>, AgentError> {
    let mut conn = state.lock_recover();
    ui::create(&mut conn,RecordKind::Task,|tx|queries::create_task(tx,&title,category_id,status_id),|model|model.id)
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub fn update_task(
    state: State<DbState>,
    id: i64,
    title: String,
    category_id: Option<i64>,
    status_id: Option<i64>,
    is_pinned: bool,
    bg_color: Option<String>,
    tracker_url: Option<String>,
    notes_md: String,
    expected_revision: Option<String>,
) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::commit(&mut conn,RecordKind::Task,id,expected_revision,|tx|queries::update_task(
        tx,
        id,
        &title,
        category_id,
        status_id,
        is_pinned,
        bg_color.as_deref(),
        tracker_url.as_deref(),
        &notes_md,
    ))
}

#[tauri::command]
pub fn reorder_tasks(state: State<DbState>, ids: Vec<i64>, expected_revisions:Option<Vec<ui::ExpectedRevision>>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::reordered(&mut conn,RecordKind::Task,&ids,expected_revisions,|tx|queries::reorder_tasks(tx,&ids))
}

#[tauri::command]
pub fn delete_task(state: State<DbState>, id: i64, expected_revision:Option<String>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::commit(&mut conn,RecordKind::Task,id,expected_revision,|tx|queries::delete_task(tx,id))
}

// ── Checkboxes ───────────────────────────────────────────────

#[tauri::command]
pub fn list_task_checkboxes(state: State<DbState>, task_id: i64) -> Result<Vec<TaskCheckbox>, String> {
    let conn = state.lock_recover();
    queries::list_task_checkboxes(&conn, task_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_task_checkbox(
    state: State<DbState>,
    task_id: i64,
    parent_id: Option<i64>,
    text: String,
    expected_revision: Option<String>,
) -> Result<ui::Created<TaskCheckbox>, AgentError> {
    let mut conn = state.lock_recover();
    let (model,snapshots)=ui::write(&mut conn,&[ui::Guard{kind:RecordKind::Task,id:task_id,expected_revision}],|tx|queries::create_task_checkbox(tx,task_id,parent_id,&text))?;
    Ok(ui::Created{model,snapshots})
}

#[tauri::command]
pub fn update_task_checkbox(
    state: State<DbState>,
    id: i64,
    text: String,
    is_checked: bool,
    expected_revision: Option<String>,
) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    let (_,snapshots)=ui::child_write(&mut conn,RecordKind::Checkbox,id,expected_revision,|tx|queries::update_task_checkbox(tx,id,&text,is_checked))?;
    Ok(ui::Commit{snapshots})
}

#[tauri::command]
pub fn reorder_task_checkboxes(
    state: State<DbState>,
    task_id: i64,
    entries: Vec<CheckboxReorderEntry>,
    expected_revision: Option<String>,
) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::commit(&mut conn,RecordKind::Task,task_id,expected_revision,|tx|queries::reorder_task_checkboxes(tx,task_id,&entries))
}

#[tauri::command]
pub fn delete_task_checkbox(state: State<DbState>, id: i64, expected_revision:Option<String>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    let (_,snapshots)=ui::child_write(&mut conn,RecordKind::Checkbox,id,expected_revision,|tx|queries::delete_task_checkbox(tx,id))?;
    Ok(ui::Commit{snapshots})
}

// ── Links ────────────────────────────────────────────────────

#[tauri::command]
pub fn list_task_links(state: State<DbState>, task_id: i64) -> Result<Vec<TaskLink>, String> {
    let conn = state.lock_recover();
    queries::list_task_links(&conn, task_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_task_link(
    state: State<DbState>,
    task_id: i64,
    url: String,
    label: Option<String>,
    expected_revision: Option<String>,
) -> Result<ui::Created<TaskLink>, AgentError> {
    let mut conn = state.lock_recover();
    let (model,snapshots)=ui::write(&mut conn,&[ui::Guard{kind:RecordKind::Task,id:task_id,expected_revision}],|tx|queries::create_task_link(tx,task_id,&url,label.as_deref()))?;
    Ok(ui::Created{model,snapshots})
}

#[tauri::command]
pub fn update_task_link(
    state: State<DbState>,
    id: i64,
    url: String,
    label: Option<String>,
    expected_revision: Option<String>,
) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    let (_,snapshots)=ui::child_write(&mut conn,RecordKind::TaskLink,id,expected_revision,|tx|queries::update_task_link(tx,id,&url,label.as_deref()))?;
    Ok(ui::Commit{snapshots})
}

#[tauri::command]
pub fn reorder_task_links(
    state: State<DbState>,
    task_id: i64,
    ids: Vec<i64>,
    expected_revision: Option<String>,
) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    ui::commit(&mut conn,RecordKind::Task,task_id,expected_revision,|tx|queries::reorder_task_links(tx,task_id,&ids))
}

#[tauri::command]
pub fn delete_task_link(state: State<DbState>, id: i64, expected_revision:Option<String>) -> Result<ui::Commit, AgentError> {
    let mut conn = state.lock_recover();
    let (_,snapshots)=ui::child_write(&mut conn,RecordKind::TaskLink,id,expected_revision,|tx|queries::delete_task_link(tx,id))?;
    Ok(ui::Commit{snapshots})
}
