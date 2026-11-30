use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    Note,
    Snippet,
    Task,
    Checkbox,
    TaskLink,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordRef {
    pub kind: RecordKind,
    pub uuid: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContentRecord {
    pub target: RecordRef,
    pub revision: String,
    pub fields: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mutation {
    pub target: RecordRef,
    pub expected_revision: Option<String>,
    pub create: bool,
    pub fields: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteGroup {
    pub request_id: String,
    pub label: String,
    pub mutations: Vec<Mutation>,
}

#[derive(Debug, Clone)]
pub struct AccessPolicy {
    pub enabled: bool,
    pub credential_id: String,
    pub modules: Vec<String>,
    pub note_folder_uuids: Vec<String>,
}

/// A current local snapshot witnessed by the trusted sync boundary before
/// assigning its first authenticated cloud owner. Never an MCP argument.
#[derive(Debug, Clone)]
pub struct InitialOwnerBinding {
    pub target: RecordRef,
    pub expected_revision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteResult {
    pub operation_id: String,
    pub records: Vec<ContentRecord>,
    pub replayed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub sequence: i64,
    pub operation_id: String,
    pub label: String,
    pub source: String,
    pub created_at: String,
    pub mutation_count: i64,
    pub unit_count: i64,
    pub undone_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub next_before: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryRevision {
    pub target: RecordRef,
    pub before: Value,
    pub after: Value,
    pub undone_by: Option<String>,
}

impl AgentError {
    pub(crate) fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl From<rusqlite::Error> for AgentError {
    fn from(_: rusqlite::Error) -> Self {
        Self::new("storage", "Database operation failed")
    }
}

impl From<serde_json::Error> for AgentError {
    fn from(_: serde_json::Error) -> Self {
        Self::new("invalid", "Invalid JSON data")
    }
}
