use super::ownership::canonical_owner;
use super::*;
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

// SQL identifiers come exclusively from this closed schema, never JSON keys.
#[derive(Clone, Copy)]
enum FieldType {
    Text,
    NullableText,
    Bool,
    Integer,
    JsonArray,
    Relation(&'static str, bool),
}
struct Field {
    name: &'static str,
    column: &'static str,
    ty: FieldType,
}
impl Field {
    fn create_only(&self) -> bool {
        matches!(self.name, "folder_uuid" | "task_uuid")
    }

    fn json_schema(&self) -> Value {
        match self.ty {
            Text => json!({"type":"string"}),
            NullableText => json!({"type":["string","null"]}),
            Bool => json!({"type":"boolean"}),
            Integer => json!({"type":"integer","minimum":0,"maximum":i32::MAX}),
            JsonArray => json!({
                "type":"array","items":{"type":"object","additionalProperties":false,
                "properties":{"url":{"type":"string"},"title":{"type":"string"}},
                "required":["url","title"]}
            }),
            Relation(_, false) => uuid_schema(),
            Relation(_, true) => json!({"anyOf":[uuid_schema(),{"type":"null"}]}),
        }
    }
}
use FieldType::*;
const NOTE: &[Field] = &[
    Field {
        name: "folder_uuid",
        column: "folder_id",
        ty: Relation("note_folders", false),
    },
    Field {
        name: "title",
        column: "title",
        ty: Text,
    },
    Field {
        name: "content",
        column: "content",
        ty: Text,
    },
    Field {
        name: "is_pinned",
        column: "is_pinned",
        ty: Bool,
    },
    Field {
        name: "pinned_sort_order",
        column: "pinned_sort_order",
        ty: Integer,
    },
];
const SNIPPET: &[Field] = &[
    Field {
        name: "name",
        column: "name",
        ty: Text,
    },
    Field {
        name: "value",
        column: "value",
        ty: Text,
    },
    Field {
        name: "description",
        column: "description",
        ty: Text,
    },
    Field {
        name: "links",
        column: "links",
        ty: JsonArray,
    },
    Field {
        name: "obsidian_note",
        column: "obsidian_note",
        ty: Text,
    },
    Field {
        name: "is_pinned",
        column: "is_pinned",
        ty: Bool,
    },
    Field {
        name: "pinned_sort_order",
        column: "pinned_sort_order",
        ty: Integer,
    },
];
const TASK: &[Field] = &[
    Field {
        name: "title",
        column: "title",
        ty: Text,
    },
    Field {
        name: "notes_md",
        column: "notes_md",
        ty: Text,
    },
    Field {
        name: "category_uuid",
        column: "category_id",
        ty: Relation("task_categories", true),
    },
    Field {
        name: "status_uuid",
        column: "status_id",
        ty: Relation("task_statuses", true),
    },
    Field {
        name: "is_pinned",
        column: "is_pinned",
        ty: Bool,
    },
    Field {
        name: "bg_color",
        column: "bg_color",
        ty: NullableText,
    },
    Field {
        name: "tracker_url",
        column: "tracker_url",
        ty: NullableText,
    },
    Field {
        name: "sort_order",
        column: "sort_order",
        ty: Integer,
    },
];
const CHECKBOX: &[Field] = &[
    Field {
        name: "task_uuid",
        column: "task_id",
        ty: Relation("tasks", false),
    },
    Field {
        name: "parent_uuid",
        column: "parent_id",
        ty: Relation("task_checkboxes", true),
    },
    Field {
        name: "text",
        column: "text",
        ty: Text,
    },
    Field {
        name: "is_checked",
        column: "is_checked",
        ty: Bool,
    },
    Field {
        name: "sort_order",
        column: "sort_order",
        ty: Integer,
    },
];
const LINK: &[Field] = &[
    Field {
        name: "task_uuid",
        column: "task_id",
        ty: Relation("tasks", false),
    },
    Field {
        name: "url",
        column: "url",
        ty: Text,
    },
    Field {
        name: "label",
        column: "label",
        ty: NullableText,
    },
    Field {
        name: "sort_order",
        column: "sort_order",
        ty: Integer,
    },
];

impl RecordKind {
    pub(crate) fn table(self) -> &'static str {
        match self {
            Self::Note => "notes",
            Self::Snippet => "shortcuts",
            Self::Task => "tasks",
            Self::Checkbox => "task_checkboxes",
            Self::TaskLink => "task_links",
        }
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Snippet => "snippet",
            Self::Task => "task",
            Self::Checkbox => "checkbox",
            Self::TaskLink => "task_link",
        }
    }
    pub(crate) fn module(self) -> &'static str {
        match self {
            Self::Note => "notes",
            Self::Snippet => "snippets",
            _ => "tasks",
        }
    }
    fn fields(self) -> &'static [Field] {
        match self {
            Self::Note => NOTE,
            Self::Snippet => SNIPPET,
            Self::Task => TASK,
            Self::Checkbox => CHECKBOX,
            Self::TaskLink => LINK,
        }
    }

    fn patch_fields(self) -> impl Iterator<Item = &'static Field> {
        // Keep the owner-selected pointer in snapshots/revisions and undo,
        // but do not grant any MCP mutation the ability to set it.
        self.fields().iter().filter(|field| field.name != "obsidian_note")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub target: RecordRef,
    pub lifecycle: String,
    // Semantic origin, not necessarily raw user_id. A proven initial binding
    // retains the original local token; actual ownership is checked separately.
    pub owner: String,
    pub fields: Value,
    pub children: Vec<Snapshot>,
}

pub(crate) fn digest(value: &impl Serialize) -> Result<String, AgentError> {
    fn canonical(value: Value) -> Value {
        match value {
            Value::Object(map) => {
                let sorted: std::collections::BTreeMap<_, _> = map.into_iter().collect();
                Value::Object(sorted.into_iter().map(|(k, v)| (k, canonical(v))).collect())
            }
            Value::Array(items) => Value::Array(items.into_iter().map(canonical).collect()),
            other => other,
        }
    }
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(
        &canonical(serde_json::to_value(value)?),
    )?)))
}

impl Snapshot {
    pub(crate) fn record(&self) -> Result<ContentRecord, AgentError> {
        let mut fields = self.fields.clone();
        if self.target.kind == RecordKind::Task {
            fields["checkboxes"] = serde_json::to_value(
                self.children
                    .iter()
                    .filter(|c| c.target.kind == RecordKind::Checkbox)
                    .map(Snapshot::record)
                    .collect::<Result<Vec<_>, _>>()?,
            )?;
            fields["links"] = serde_json::to_value(
                self.children
                    .iter()
                    .filter(|c| c.target.kind == RecordKind::TaskLink)
                    .map(Snapshot::record)
                    .collect::<Result<Vec<_>, _>>()?,
            )?;
        }
        Ok(ContentRecord {
            target: self.target.clone(),
            revision: digest(self)?,
            fields,
        })
    }
}

pub(crate) fn valid_uuid(uuid: &str) -> Result<(), AgentError> {
    match uuid::Uuid::parse_str(uuid) {
        Ok(parsed) if parsed.to_string() == uuid => Ok(()),
        _ => Err(AgentError::new("invalid", "Expected canonical UUID")),
    }
}

pub(super) fn uuid_schema() -> Value {
    json!({"type":"string","format":"uuid","pattern":"^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$"})
}

/// Advertise the same field allowlist enforced by validate_patch.
pub(super) fn write_fields_schema(kind: RecordKind, create: bool) -> Value {
    let fields = || kind.patch_fields().filter(|f| create || !f.create_only());
    let properties = fields()
        .map(|f| (f.name.to_owned(), f.json_schema()))
        .collect::<Map<_, _>>();
    let required = fields()
        .filter(|f| matches!(f.ty, Relation(_, false)))
        .map(|f| f.name)
        .collect::<Vec<_>>();
    json!({"type":"object","properties":properties,"required":required,
        "additionalProperties":false,"minProperties":usize::from(!create)})
}

pub(super) fn validate_write_patch(mutation: &Mutation) -> Result<(), AgentError> {
    validate_patch(mutation)?;
    let fields = mutation.fields.as_object().unwrap();
    let valid = if mutation.create {
        mutation.expected_revision.is_none()
            && mutation.target.kind.patch_fields().all(|f| {
                !matches!(f.ty, Relation(_, false)) || fields.contains_key(f.name)
            })
    } else {
        !fields.is_empty()
            && mutation.expected_revision.as_ref().is_some_and(|s| !s.is_empty())
    };
    if valid {
        Ok(())
    } else {
        Err(AgentError::new(
            "invalid",
            "Missing or unexpected patch fields or revision",
        ))
    }
}

pub(crate) fn identity(
    conn: &Connection,
    table: &'static str,
    uuid: &str,
) -> Result<(i64, String, String), AgentError> {
    let mut statement = conn.prepare(&format!(
        "SELECT id,sync_status,user_id FROM {table} WHERE uuid=?1 LIMIT 2"
    ))?;
    let rows = statement
        .query_map([uuid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    match rows.len() {
        0 => Err(AgentError::new("not_found", "Record does not exist")),
        1 => Ok(rows.into_iter().next().unwrap()),
        _ => Err(AgentError::new("conflict", "Ambiguous record UUID")),
    }
}

fn live_identity(
    conn: &Connection,
    table: &'static str,
    uuid: &str,
) -> Result<(i64, String), AgentError> {
    let (id, lifecycle, owner) = identity(conn, table, uuid)?;
    if lifecycle == "deleted" {
        return Err(AgentError::new("deleted", "Record was deleted"));
    }
    Ok((id, owner))
}

pub(crate) fn read(conn: &Connection, target: &RecordRef) -> Result<Snapshot, AgentError> {
    let mut snapshot = read_one(conn, target)?;
    if target.kind == RecordKind::Task {
        let (id, _) = live_identity(conn, "tasks", &target.uuid)?;
        for kind in [RecordKind::Checkbox, RecordKind::TaskLink] {
            let mut statement = conn.prepare(&format!(
                "SELECT uuid FROM {} WHERE task_id=?1 AND sync_status!='deleted' ORDER BY uuid",
                kind.table()
            ))?;
            let uuids = statement
                .query_map([id], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for uuid in uuids {
                snapshot
                    .children
                    .push(read_one(conn, &RecordRef { kind, uuid })?);
            }
        }
    }
    Ok(snapshot)
}

fn read_one(conn: &Connection, target: &RecordRef) -> Result<Snapshot, AgentError> {
    valid_uuid(&target.uuid)?;
    let (id, raw_owner) = live_identity(conn, target.kind.table(), &target.uuid)?;
    let owner = canonical_owner(conn, target, &raw_owner)?;
    let descriptors = target.kind.fields();
    let columns = descriptors
        .iter()
        .map(|f| f.column)
        .collect::<Vec<_>>()
        .join(",");
    let values = conn.query_row(
        &format!("SELECT {columns} FROM {} WHERE id=?1", target.kind.table()),
        [id],
        |row| {
            (0..descriptors.len())
                .map(|i| row.get::<_, SqlValue>(i))
                .collect::<Result<Vec<_>, _>>()
        },
    )?;
    let mut fields = Map::new();
    for (field, value) in descriptors.iter().zip(values) {
        let value = match (field.ty, value) {
            (Relation(table, _), SqlValue::Integer(id)) => {
                let uuid: String = conn.query_row(
                    &format!("SELECT uuid FROM {table} WHERE id=?1"),
                    [id],
                    |r| r.get(0),
                )?;
                live_identity(conn, table, &uuid)?;
                Value::String(uuid)
            }
            (Bool, SqlValue::Integer(v)) if v == 0 || v == 1 => Value::Bool(v != 0),
            (Integer, SqlValue::Integer(v)) => json!(v),
            (JsonArray, SqlValue::Text(v)) => serde_json::from_str::<Value>(&v)?,
            (Text | NullableText, SqlValue::Text(v)) => Value::String(v),
            (NullableText | Relation(_, true), SqlValue::Null) => Value::Null,
            _ => return Err(AgentError::new("invalid", "Invalid stored field type")),
        };
        fields.insert(field.name.into(), value);
    }
    let snapshot = Snapshot {
        target: target.clone(),
        lifecycle: "live".into(),
        owner,
        fields: Value::Object(fields),
        children: vec![],
    };
    validate_relations(conn, &snapshot)?;
    Ok(snapshot)
}

pub fn get_record(conn: &Connection, target: &RecordRef) -> Result<ContentRecord, AgentError> {
    read(conn, target)?.record()
}

/// Preflight the bounded external response in the caller's read transaction
/// before materializing any content or a full task aggregate in Rust. The
/// serialized wire limit is checked separately (JSON escaping adds bytes).
pub(super) fn get_bounded_record(conn: &Connection, target: &RecordRef) -> Result<ContentRecord, AgentError> {
    bounded_snapshot(conn, target, 96 * 1024, 128)?.record()
}

pub(super) fn bounded_snapshot(conn: &Connection, target: &RecordRef, max_bytes: u64, max_children: u64) -> Result<Snapshot, AgentError> {
    let too_large = || AgentError::new("result_too_large", "Stored record exceeds the MCP read budget");
    let (id, _) = live_identity(conn, target.kind.table(), &target.uuid)?;
    let mut bytes: u64 = conn.query_row(
        &format!("SELECT {} FROM {} r WHERE r.id=?1", field_bytes(target.kind), target.kind.table()),
        [id], |r| r.get(0),
    )?;
    if bytes > max_bytes {
        return Err(too_large());
    }
    if target.kind == RecordKind::Task {
        let mut children = 0;
        for kind in [RecordKind::Checkbox, RecordKind::TaskLink] {
            let mut stmt = conn.prepare(&format!(
                "SELECT {} FROM {} r WHERE r.task_id=?1 AND r.sync_status!='deleted' LIMIT ?2",
                field_bytes(kind), kind.table()
            ))?;
            let mut rows = stmt.query(params![id, max_children + 1 - children])?;
            while let Some(row) = rows.next()? {
                children += 1;
                bytes = bytes.saturating_add(row.get::<_, u64>(0)?);
                if bytes > max_bytes || children > max_children {
                    return Err(too_large());
                }
            }
        }
    }
    read(conn, target)
}

fn field_bytes(kind: RecordKind) -> String {
    // For a direct column SQLite obtains octet_length from metadata without
    // materializing the text; CAST-to-blob would force loading it first.
    let mut sizes = vec!["octet_length(r.uuid)".to_owned()];
    for f in kind.fields() {
        let expr = match f.ty {
            Relation(table, _) => format!("(SELECT octet_length(uuid) FROM {table} WHERE id=r.{})", f.column),
            _ => format!("octet_length(r.{})", f.column),
        };
        sizes.push(format!("coalesce({expr},0)"));
    }
    sizes.join("+")
}

pub(crate) fn validate_patch(mutation: &Mutation) -> Result<(), AgentError> {
    valid_uuid(&mutation.target.uuid)?;
    let map = mutation
        .fields
        .as_object()
        .ok_or_else(|| AgentError::new("invalid", "Patch must be an object"))?;
    for (key, value) in map {
        let field = mutation
            .target
            .kind
            .patch_fields()
            .find(|f| f.name == key)
            .ok_or_else(|| AgentError::new("invalid", "Unknown or read-only field"))?;
        if !mutation.create && field.create_only() {
            return Err(AgentError::new(
                "invalid",
                "Moving records is not supported",
            ));
        }
        let valid = match field.ty {
            Text => value.is_string(),
            NullableText => value.is_null() || value.is_string(),
            Bool => value.is_boolean(),
            Integer => value
                .as_i64()
                .is_some_and(|v| (0..=i32::MAX as i64).contains(&v)),
            JsonArray => value.as_array().is_some_and(|items| {
                items.iter().all(|item| {
                    item.as_object().is_some_and(|map| {
                        map.keys().all(|k| matches!(k.as_str(), "url" | "title"))
                            && map.get("url").is_some_and(Value::is_string)
                            && map.get("title").is_some_and(Value::is_string)
                    })
                })
            }),
            Relation(_, nullable) => {
                (nullable && value.is_null())
                    || value.as_str().is_some_and(|s| valid_uuid(s).is_ok())
            }
        };
        if !valid {
            return Err(AgentError::new("invalid", "Invalid field type or value"));
        }
    }
    Ok(())
}

pub(crate) fn new_snapshot(conn: &Connection, mutation: &Mutation) -> Result<Snapshot, AgentError> {
    let mut fields = Map::new();
    for field in mutation.target.kind.fields() {
        let default = match field.ty {
            Text => json!(""),
            NullableText | Relation(_, true) => Value::Null,
            Bool => json!(false),
            Integer => json!(0),
            JsonArray => json!([]),
            Relation(_, false) => mutation
                .fields
                .get(field.name)
                .cloned()
                .ok_or_else(|| AgentError::new("invalid", "Missing required relation"))?,
        };
        fields.insert(field.name.into(), default);
    }
    for (key, value) in mutation.fields.as_object().unwrap() {
        fields.insert(key.clone(), value.clone());
    }
    let owner = match mutation.target.kind {
        RecordKind::Note => {
            live_identity(
                conn,
                "note_folders",
                fields["folder_uuid"].as_str().unwrap(),
            )?
            .1
        }
        RecordKind::Checkbox | RecordKind::TaskLink => {
            live_identity(conn, "tasks", fields["task_uuid"].as_str().unwrap())?.1
        }
        _ => String::new(),
    };
    Ok(Snapshot {
        target: mutation.target.clone(),
        lifecycle: "live".into(),
        owner,
        fields: Value::Object(fields),
        children: vec![],
    })
}

fn validate_relations(conn: &Connection, snapshot: &Snapshot) -> Result<(), AgentError> {
    // A bound record's semantic token can be empty. Never use that token as
    // authorization: relationships must agree with the actual persisted owner.
    let raw_owner = match identity(conn, snapshot.target.kind.table(), &snapshot.target.uuid) {
        Ok((_, _, owner)) => owner,
        Err(e) if e.code == "not_found" => snapshot.owner.clone(), // not-yet-inserted create
        Err(e) => return Err(e),
    };
    validate_relations_as(conn, snapshot, &raw_owner)
}

pub(crate) fn validate_relations_as(
    conn: &Connection,
    snapshot: &Snapshot,
    raw_owner: &str,
) -> Result<(), AgentError> {
    for field in snapshot.target.kind.fields() {
        if let Relation(table, _) = field.ty {
            if let Some(uuid) = snapshot.fields[field.name].as_str() {
                let (_, owner) = live_identity(conn, table, uuid)?;
                // Empty owners are existing local-unsynced records/defaults.
                if !owner.is_empty() && !raw_owner.is_empty() && owner != raw_owner {
                    return Err(AgentError::new(
                        "conflict",
                        "Relation belongs to a different owner",
                    ));
                }
            }
        }
    }
    if snapshot.target.kind == RecordKind::Checkbox {
        let task = snapshot.fields["task_uuid"].as_str().unwrap();
        let mut parent = snapshot.fields["parent_uuid"].as_str().map(str::to_owned);
        let mut seen = BTreeSet::from([snapshot.target.uuid.clone()]);
        while let Some(uuid) = parent {
            // Existing UI/reorder supports zero-based depth 3: the current
            // node plus up to three ancestors, i.e. four distinct nodes.
            if !seen.insert(uuid.clone()) || seen.len() > 4 {
                return Err(AgentError::new(
                    "invalid",
                    "Checkbox cycle or maximum depth exceeded",
                ));
            }
            let (id, _) = live_identity(conn, "task_checkboxes", &uuid)?;
            let (parent_task,next): (String,Option<String>) = conn.query_row(
                "SELECT t.uuid,p.uuid FROM task_checkboxes c JOIN tasks t ON t.id=c.task_id LEFT JOIN task_checkboxes p ON p.id=c.parent_id WHERE c.id=?1", [id], |r| Ok((r.get(0)?,r.get(1)?)))?;
            if parent_task != task {
                return Err(AgentError::new(
                    "invalid",
                    "Checkbox parent must belong to the same task",
                ));
            }
            parent = next;
        }
    }
    Ok(())
}

pub(crate) fn write(
    conn: &Connection,
    snapshot: &Snapshot,
    create: bool,
) -> Result<(), AgentError> {
    validate_relations(conn, snapshot)?;
    let fields = snapshot.target.kind.fields();
    let mut values = Vec::<SqlValue>::new();
    for field in fields {
        let value = &snapshot.fields[field.name];
        values.push(match field.ty {
            Relation(table, _) if !value.is_null() => {
                SqlValue::Integer(live_identity(conn, table, value.as_str().unwrap())?.0)
            }
            Bool => SqlValue::Integer(i64::from(value.as_bool().unwrap())),
            Integer => SqlValue::Integer(value.as_i64().unwrap()),
            JsonArray => SqlValue::Text(serde_json::to_string(value)?),
            _ if value.is_null() => SqlValue::Null,
            _ => SqlValue::Text(value.as_str().unwrap().into()),
        });
    }
    let now = now();
    if create {
        let mut columns = fields.iter().map(|f| f.column).collect::<Vec<_>>();
        columns.extend(["uuid", "user_id", "updated_at", "sync_status"]);
        values.extend([
            SqlValue::Text(snapshot.target.uuid.clone()),
            SqlValue::Text(snapshot.owner.clone()),
            SqlValue::Text(now.clone()),
            SqlValue::Text("pending".into()),
        ]);
        if snapshot.target.kind != RecordKind::Snippet {
            columns.push("created_at");
            values.push(SqlValue::Text(now));
        }
        let placeholders = vec!["?"; values.len()].join(",");
        conn.execute(
            &format!(
                "INSERT INTO {} ({}) VALUES ({placeholders})",
                snapshot.target.kind.table(),
                columns.join(",")
            ),
            params_from_iter(values),
        )?;
    } else {
        let assignments = fields
            .iter()
            .map(|f| format!("{}=?", f.column))
            .collect::<Vec<_>>()
            .join(",");
        values.extend([
            SqlValue::Text(now),
            SqlValue::Text(snapshot.target.uuid.clone()),
        ]);
        let count = conn.execute(&format!("UPDATE {} SET {assignments},updated_at=?,sync_status='pending' WHERE uuid=? AND sync_status!='deleted'", snapshot.target.kind.table()),params_from_iter(values))?;
        if count != 1 {
            return Err(AgentError::new(
                "conflict",
                "Record changed or UUID is ambiguous",
            ));
        }
    }
    Ok(())
}

pub(crate) fn now() -> String {
    chrono::Utc::now()
        .naive_utc()
        .format("%Y-%m-%d %H:%M:%S%.f")
        .to_string()
}

pub(crate) fn tombstone(conn: &Connection, snapshot: &Snapshot) -> Result<Snapshot, AgentError> {
    let mut deleted = snapshot.clone();
    for child in &snapshot.children {
        tombstone(conn, child)?;
    }
    let count = conn.execute(&format!("UPDATE {} SET sync_status='deleted',updated_at=?1 WHERE uuid=?2 AND sync_status!='deleted'", snapshot.target.kind.table()),params![now(),snapshot.target.uuid])?;
    if count != 1 {
        return Err(AgentError::new("conflict", "Cannot delete changed record"));
    }
    deleted.lifecycle = "deleted".into();
    for child in &mut deleted.children {
        child.lifecycle = "deleted".into();
    }
    Ok(deleted)
}

pub(crate) fn restore(
    conn: &Connection,
    before: &Snapshot,
    after: &Snapshot,
) -> Result<Snapshot, AgentError> {
    // Deletion/absence was rejected by the aggregate witness. Never resurrect.
    for child in after.children.iter().rev() {
        if !before.children.iter().any(|old| old.target == child.target) {
            tombstone(conn, child)?;
        }
    }
    write(conn, before, false)?;
    // Both complete trees are valid, but restoring edges one by one can make
    // a transient cycle (A->B before, B->A after). Disconnect the old edges
    // inside the transaction, then install the validated before-image edges.
    for child in &before.children {
        if child.target.kind == RecordKind::Checkbox {
            conn.execute(
                "UPDATE task_checkboxes SET parent_id=NULL WHERE uuid=?1",
                [&child.target.uuid],
            )?;
        }
    }
    for child in &before.children {
        write(conn, child, false)?;
    }
    read(conn, &before.target)
}
