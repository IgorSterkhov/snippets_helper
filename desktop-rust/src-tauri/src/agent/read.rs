//! Allowlisted read queries. Authorization and content share one SQLite snapshot.
use super::{store, AccessPolicy, AgentError, RecordKind, RecordRef};
use rusqlite::{functions::FunctionFlags, params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

const MAX_LABEL_CHARS: usize = 200;
const MAX_QUERY_CHARS: usize = 256;
const MAX_PAGE: u32 = 50;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SearchKind {
    Note,
    Snippet,
    Task,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MetadataKind {
    Category,
    Status,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Search {
    kind: SearchKind,
    #[serde(default)]
    query: String,
    #[serde(default = "default_limit")]
    limit: u32,
    after_uuid: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    #[serde(default = "default_limit")]
    limit: u32,
    after_uuid: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MetadataPage {
    kind: MetadataKind,
    #[serde(default = "default_limit")]
    limit: u32,
    after_uuid: Option<String>,
}

fn default_limit() -> u32 {
    20
}

pub(super) enum Call {
    Search(Search),
    Get(RecordRef),
    Folders(Page),
    TaskMetadata(MetadataPage),
}

fn decode<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, ()> {
    serde_json::from_value(params).map_err(|_| ())
}

fn page_ok(limit: u32, after: Option<&str>) -> bool {
    (1..=MAX_PAGE).contains(&limit) && after.is_none_or(|s| store::valid_uuid(s).is_ok())
}

impl Call {
    pub fn parse(name: &str, args: Value) -> Result<Option<Self>, ()> {
        Ok(Some(match name {
            "search_records" => {
                let p: Search = decode(args)?;
                if !page_ok(p.limit, p.after_uuid.as_deref())
                    || p.query.chars().count() > MAX_QUERY_CHARS
                {
                    return Err(());
                }
                Self::Search(p)
            }
            "get_record" => {
                let target: RecordRef = decode(args)?;
                store::valid_uuid(&target.uuid).map_err(|_| ())?;
                Self::Get(target)
            }
            "list_note_folders" => {
                let p: Page = decode(args)?;
                if !page_ok(p.limit, p.after_uuid.as_deref()) {
                    return Err(());
                }
                Self::Folders(p)
            }
            "list_task_metadata" => {
                let p: MetadataPage = decode(args)?;
                if !page_ok(p.limit, p.after_uuid.as_deref()) {
                    return Err(());
                }
                Self::TaskMetadata(p)
            }
            _ => return Ok(None),
        }))
    }

    pub fn execute(self, conn: &Connection, policy: &AccessPolicy) -> Result<Value, AgentError> {
        match self {
            Self::Search(p) => search(conn, policy, p),
            Self::Get(target) => get(conn, policy, &target),
            Self::Folders(p) => {
                require(policy, "notes")?;
                named_page(conn, "SELECT f.uuid,CASE WHEN octet_length(f.name)<=8192 THEN substr(f.name,1,200) ELSE '[Long name]' END FROM note_folders f
                    WHERE f.uuid>?1 AND f.sync_status!='deleted' AND f.uuid IN (SELECT value FROM json_each(?3))
                    AND octet_length(f.uuid)=36
                    AND f.uuid IN (SELECT uuid FROM note_folders GROUP BY uuid HAVING count(*)=1)
                    ORDER BY f.uuid LIMIT ?2", p.limit, p.after_uuid.as_deref(),
                    serde_json::to_string(&policy.note_folder_uuids)?, "folder")
            }
            Self::TaskMetadata(p) => {
                require(policy, "tasks")?;
                let (table, label) = match p.kind {
                    MetadataKind::Category => ("task_categories", "category"),
                    MetadataKind::Status => ("task_statuses", "status"),
                };
                named_page(
                    conn,
                    &format!(
                        "SELECT uuid,CASE WHEN octet_length(name)<=8192 THEN substr(name,1,200) ELSE '[Long name]' END FROM {table}
                    WHERE uuid>?1 AND sync_status!='deleted' AND ?3=''
                    AND octet_length(uuid)=36
                    AND uuid IN (SELECT uuid FROM {table} GROUP BY uuid HAVING count(*)=1)
                    ORDER BY uuid LIMIT ?2"
                    ),
                    p.limit,
                    p.after_uuid.as_deref(),
                    String::new(),
                    label,
                )
            }
        }
    }
}

pub(super) fn tools() -> Vec<Value> {
    let limit = json!({"type":"integer","minimum":1,"maximum":MAX_PAGE,"default":default_limit()});
    let after = json!({"type":["string","null"],"format":"uuid","description":"next_after_uuid from the previous page"});
    let schema = |name, description, properties, required| {
        json!({
            "name":name,"description":description,"annotations":{"readOnlyHint":true},
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
        })
    };
    vec![
        schema("search_records", "Find permitted notes, snippets or tasks by title. Returns summaries, not bodies.", json!({
            "kind":{"enum":["note","snippet","task"]}, "query":{"type":"string","maxLength":MAX_QUERY_CHARS}, "limit":limit, "after_uuid":after
        }), json!(["kind"])),
        schema("get_record", "Read one permitted record by UUID with its revision. Tasks include checklist items and links.", json!({
            "kind":{"enum":["note","snippet","task","checkbox","task_link"]}, "uuid":{"type":"string","format":"uuid"}
        }), json!(["kind","uuid"])),
        schema("list_note_folders", "List explicitly permitted note folders, not their unselected descendants.", json!({"limit":limit,"after_uuid":after}), json!([])),
        schema("list_task_metadata", "List available categories or statuses for permitted tasks.", json!({
            "kind":{"enum":["category","status"]},"limit":limit,"after_uuid":after
        }), json!(["kind"])),
    ]
}

fn forbidden() -> AgentError {
    AgentError::new(
        "forbidden",
        "Record or module is not available to this credential",
    )
}

fn require(policy: &AccessPolicy, module: &str) -> Result<(), AgentError> {
    if policy.enabled && policy.modules.iter().any(|m| m == module) {
        Ok(())
    } else {
        Err(forbidden())
    }
}

fn get(conn: &Connection, policy: &AccessPolicy, target: &RecordRef) -> Result<Value, AgentError> {
    require(policy, target.kind.module())?;
    if target.kind == RecordKind::Note {
        let folder: Option<String> = conn
            .query_row(
                "SELECT f.uuid FROM notes n JOIN note_folders f ON f.id=n.folder_id
             WHERE n.uuid=?1 AND n.sync_status!='deleted' AND f.sync_status!='deleted'",
                [&target.uuid],
                |r| r.get(0),
            )
            .optional()?;
        if !folder.is_some_and(|f| policy.note_folder_uuids.contains(&f)) {
            return Err(forbidden());
        }
    }
    Ok(serde_json::to_value(store::get_bounded_record(
        conn, target,
    )?)?)
}

fn search(conn: &Connection, policy: &AccessPolicy, p: Search) -> Result<Value, AgentError> {
    let (kind, from, title, scope) = match p.kind {
        SearchKind::Note => (RecordKind::Note, "notes r JOIN note_folders f ON f.id=r.folder_id", "r.title",
            "AND f.sync_status!='deleted' AND f.uuid IN (SELECT value FROM json_each(?4))
             AND f.uuid IN (SELECT uuid FROM note_folders GROUP BY uuid HAVING count(*)=1)
             AND (f.user_id='' OR r.user_id='' OR r.user_id=f.user_id)"),
        SearchKind::Snippet => (RecordKind::Snippet, "shortcuts r", "r.name", "AND ?4='[]'"),
        SearchKind::Task => (RecordKind::Task, "tasks r", "r.title", "AND ?4='[]'
            AND (r.category_id IS NULL OR EXISTS(SELECT 1 FROM task_categories c WHERE c.id=r.category_id
                 AND c.sync_status!='deleted' AND (c.user_id='' OR r.user_id='' OR c.user_id=r.user_id)
                 AND c.uuid IN (SELECT uuid FROM task_categories GROUP BY uuid HAVING count(*)=1)))
            AND (r.status_id IS NULL OR EXISTS(SELECT 1 FROM task_statuses s WHERE s.id=r.status_id
                 AND s.sync_status!='deleted' AND (s.user_id='' OR r.user_id='' OR s.user_id=r.user_id)
                 AND s.uuid IN (SELECT uuid FROM task_statuses GROUP BY uuid HAVING count(*)=1)))"),
    };
    require(policy, kind.module())?;
    let folders = if kind == RecordKind::Note {
        serde_json::to_string(&policy.note_folder_uuids)?
    } else {
        "[]".into()
    };
    // SQLite lower() only folds ASCII. Fold the bounded summary title, not
    // the body or an arbitrarily long stored title.
    conn.create_scalar_function(
        "kh_mcp_fold_title",
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DIRECTONLY
            | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| Ok(context.get::<String>(0)?.to_lowercase()),
    )?;
    let table = kind.table();
    let title = format!("(CASE WHEN octet_length({title})<=8192 THEN substr({title},1,{MAX_LABEL_CHARS}) ELSE '[Long title]' END)");
    let mut stmt = conn.prepare(&format!("SELECT r.uuid,{title} FROM {from}
        WHERE r.uuid>?1 AND octet_length(r.uuid)=36 AND r.sync_status!='deleted' AND instr(kh_mcp_fold_title({title}),?3)>0 {scope}
        AND r.uuid IN (SELECT uuid FROM {table} GROUP BY uuid HAVING count(*)=1)
        AND NOT EXISTS (SELECT 1 FROM agent_owner_bindings b WHERE b.record_kind=?5 AND b.record_uuid=r.uuid AND b.account_id!=r.user_id)
        ORDER BY r.uuid LIMIT ?2"))?;
    let rows = stmt.query_map(
        params![
            p.after_uuid.as_deref().unwrap_or(""),
            p.limit + 1,
            p.query.to_lowercase(),
            folders,
            kind.name()
        ],
        read_named,
    )?;
    build_page(
        rows,
        p.limit,
        |uuid, title| json!({"target":RecordRef{kind,uuid},"title":title}),
    )
}

fn named_page(
    conn: &Connection,
    sql: &str,
    limit: u32,
    after: Option<&str>,
    scope: String,
    kind: &str,
) -> Result<Value, AgentError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![after.unwrap_or(""), limit + 1, scope], read_named)?;
    build_page(
        rows,
        limit,
        |uuid, name| json!({"uuid":uuid,"name":name,"kind":kind}),
    )
}

fn read_named(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String)> {
    Ok((r.get(0)?, r.get(1)?))
}

fn build_page(
    rows: impl Iterator<Item = rusqlite::Result<(String, String)>>,
    limit: u32,
    item: impl Fn(String, String) -> Value,
) -> Result<Value, AgentError> {
    let mut items = Vec::with_capacity(limit as usize);
    let mut last = None;
    let mut next = None;
    for row in rows {
        let (uuid, title) = row?;
        store::valid_uuid(&uuid)?;
        if items.len() == limit as usize {
            next = last;
            break;
        }
        last = Some(uuid.clone());
        items.push(item(uuid, title));
    }
    Ok(json!({"items":items,"next_after_uuid":next}))
}
