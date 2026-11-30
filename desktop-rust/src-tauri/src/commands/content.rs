use crate::{
    agent::{ui, AgentError, RecordKind},
    db::DbState,
};
use tauri::State;

/// Trusted desktop only; local IDs are never exposed through MCP tools.
#[tauri::command]
pub fn get_content_snapshot(
    state: State<DbState>,
    kind: RecordKind,
    id: Option<i64>,
    uuid: Option<String>,
) -> Result<ui::ContentSnapshot, AgentError> {
    ui::snapshot(&mut state.lock_recover(), kind, id, uuid.as_deref())
}
