//! A local pause is not a sync_status or a winner. Only comparison::observe
//! starts one, inside the same owner-verified transaction as its evidence.
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};

type Changes = Map<String, Value>;

pub(super) fn remember_folder(c: &Connection, id: i64, folder: &str) -> Result<(), String> {
    if folder.is_empty() {
        return Ok(());
    }
    c.execute(
        "WITH RECURSIVE ancestors(uuid) AS (
        SELECT ?2 UNION SELECT p.uuid FROM ancestors a JOIN note_folders f ON f.uuid=a.uuid
        JOIN note_folders p ON p.id=f.parent_id)
        INSERT OR IGNORE INTO sync_comparison_hold_folders SELECT ?1,uuid FROM ancestors",
        params![id, folder],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Default)]
pub(super) struct Holds {
    direct: HashMap<String, HashSet<String>>,
    folders: HashSet<String>,
    unsafe_moves: HashSet<String>,
}

impl Holds {
    /// Source rows are owner-verified. Capture folder witnesses independently
    /// of the size/availability of either text snapshot. Numeric parents on a
    /// legacy wire page and local SQLite IDs may have different meanings.
    pub fn load(c: &Connection, scope: &str, changes: &Changes) -> Result<Self, String> {
        let mut out = Self::default();
        let mut notes = HashMap::new();
        let mut query = c
            .prepare(
                "SELECT c.id,c.kind,c.record_uuid FROM sync_comparisons c
            JOIN sync_comparison_holds h ON h.comparison_id=c.id WHERE c.scope=?1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = query.query([scope]).map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let (id, kind, u): (i64, String, String) = (
                r.get(0).map_err(|e| e.to_string())?,
                r.get(1).map_err(|e| e.to_string())?,
                r.get(2).map_err(|e| e.to_string())?,
            );
            if kind == "notes" {
                notes.insert(u.clone(), id);
            }
            out.direct.entry(kind).or_default().insert(u);
        }
        if notes.is_empty()
            || !(changes.contains_key("notes") || changes.contains_key("note_folders"))
        {
            return Ok(out);
        }
        if !changes.contains_key("note_folders") {
            // Typical retry has only a note edit. No folder operation could
            // cascade here; avoid scanning unrelated folder trees.
            for row in changes["notes"].as_array().into_iter().flatten() {
                let Some(id) = row["uuid"].as_str().and_then(|u| notes.get(u)) else {
                    continue;
                };
                if let Some(folder) = row["folder_uuid"].as_str().filter(|f| !f.is_empty()) {
                    remember_folder(c, *id, folder)?;
                } else if let Some(number) = row["folder_id"].as_i64() {
                    if let Some(folder) = c
                        .query_row("SELECT uuid FROM note_folders WHERE id=?1", [number], |r| {
                            r.get::<_, String>(0)
                        })
                        .optional()
                        .map_err(|e| e.to_string())?
                    {
                        remember_folder(c, *id, &folder)?;
                    }
                }
            }
            return Ok(out);
        }
        let folder_rows = changes
            .get("note_folders")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        let mut ids: HashMap<i64, HashSet<String>> = HashMap::new();
        let mut local_parents = HashMap::new();
        let mut unsafe_folders = HashSet::new();
        let mut edges: HashMap<String, HashSet<String>> = HashMap::new();
        let mut q=c.prepare("SELECT f.id,f.uuid,f.parent_id,p.uuid,f.sync_status='deleted' FROM note_folders f LEFT JOIN note_folders p ON p.id=f.parent_id").map_err(|e|e.to_string())?;
        let mut rows = q.query([]).map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let (id, u, parent_id, parent, deleted): (
                i64,
                String,
                Option<i64>,
                Option<String>,
                bool,
            ) = (
                r.get(0).map_err(|e| e.to_string())?,
                r.get(1).map_err(|e| e.to_string())?,
                r.get(2).map_err(|e| e.to_string())?,
                r.get(3).map_err(|e| e.to_string())?,
                r.get(4).map_err(|e| e.to_string())?,
            );
            if deleted || (parent_id.is_some() && parent.is_none()) {
                unsafe_folders.insert(u.clone());
            }
            ids.entry(id).or_default().insert(u.clone());
            local_parents.insert(u.clone(), parent_id);
            edges.entry(u).or_default().extend(parent);
        }
        let local_ids: HashSet<_> = ids.keys().copied().collect();
        for row in folder_rows.clone() {
            if let (Some(id), Some(u)) = (row["id"].as_i64(), row["uuid"].as_str()) {
                ids.entry(id).or_default().insert(u.into());
            }
        }
        let mut moves = Vec::new();
        for row in folder_rows {
            let Some(u) = row["uuid"].as_str() else {
                continue;
            };
            let pid = row["parent_id"].as_i64();
            let parents = edges.entry(u.into()).or_default();
            if let Some(p) = row["parent_uuid"].as_str() {
                parents.insert(p.into());
            }
            if let Some(candidates) = pid.and_then(|p| ids.get(&p)) {
                parents.extend(candidates.iter().cloned());
            }
            if row["is_deleted"] == true || pid.is_some_and(|p| !local_ids.contains(&p)) {
                unsafe_folders.insert(u.into());
            }
            if local_parents.get(u).is_some_and(|old| *old != pid) {
                moves.push(u.to_owned());
            }
        }
        let mut seeds: HashMap<i64, BTreeSet<String>> = HashMap::new();
        let mut q=c.prepare("SELECT h.comparison_id,h.folder_uuid FROM sync_comparison_hold_folders h JOIN sync_comparisons c ON c.id=h.comparison_id WHERE c.scope=?1
            UNION SELECT c.id,f.uuid FROM sync_comparisons c JOIN sync_comparison_holds h ON h.comparison_id=c.id
            JOIN notes n ON n.uuid=c.record_uuid JOIN note_folders f ON f.id=n.folder_id WHERE c.kind='notes' AND c.scope=?1").map_err(|e|e.to_string())?;
        let mut rows = q.query([scope]).map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            seeds
                .entry(r.get(0).map_err(|e| e.to_string())?)
                .or_default()
                .insert(r.get(1).map_err(|e| e.to_string())?);
        }
        for row in changes
            .get("notes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(id) = row["uuid"].as_str().and_then(|u| notes.get(u)) else {
                continue;
            };
            let set = seeds.entry(*id).or_default();
            if let Some(p) = row["folder_uuid"].as_str().filter(|s| !s.is_empty()) {
                set.insert(p.into());
            } else if let Some(found) = row["folder_id"].as_i64().and_then(|i| ids.get(&i)) {
                set.extend(found.iter().cloned());
            }
        }
        let mut save=c.prepare("INSERT OR IGNORE INTO sync_comparison_hold_folders(comparison_id,folder_uuid) VALUES(?1,?2)").map_err(|e|e.to_string())?;
        for (id, roots) in seeds {
            let ancestors = closure(&edges, roots);
            for u in ancestors {
                save.execute(params![id, u]).map_err(|e| e.to_string())?;
                out.folders.insert(u);
            }
        }
        // A move beneath an already deleted/missing ancestor hides the local
        // note even if the incoming page does not itself contain a tombstone.
        if !moves.is_empty() {
            let safe = rooted_paths(&edges, &unsafe_folders);
            out.unsafe_moves.extend(
                moves
                    .into_iter()
                    .filter(|u| out.folders.contains(u) && !safe.contains(u)),
            );
        }
        Ok(out)
    }

    pub fn direct(&self, table: &str, u: &str) -> bool {
        self.direct.get(table).is_some_and(|ids| ids.contains(u))
    }
    pub fn blocks(&self, table: &str, row: &Value) -> bool {
        let Some(u) = row["uuid"].as_str() else {
            return false;
        };
        self.direct(table, u)
            || (table == "note_folders"
                && ((row["is_deleted"] == true && self.folders.contains(u))
                    || self.unsafe_moves.contains(u)))
    }
    pub fn count(&self) -> usize {
        self.direct.values().map(HashSet::len).sum()
    }
    pub fn message(&self) -> Option<String> {
        (!self.direct.is_empty()).then(||format!("Sync conflict: {} note/snippet record(s) paused. Other records can synchronize. View saved versions in Settings → Sync → View sync conflicts.",self.count()))
    }
}

// Iterative: very deep user trees and malformed cycles must not recurse on
// the stack. A node is safe only when *every* plausible old/new parent path
// terminates at a known, live root. Cycles never enter the ready set.
fn rooted_paths(
    edges: &HashMap<String, HashSet<String>>,
    unsafe_folders: &HashSet<String>,
) -> HashSet<String> {
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut remaining = HashMap::new();
    let mut ready = Vec::new();
    for (u, parents) in edges {
        if unsafe_folders.contains(u) {
            continue;
        }
        if parents.is_empty() {
            ready.push(u.as_str());
        }
        remaining.insert(u.as_str(), parents.len());
        for p in parents {
            children.entry(p).or_default().push(u);
        }
    }
    let mut safe = HashSet::new();
    while let Some(u) = ready.pop() {
        safe.insert(u.to_owned());
        for &child in children.get(u).into_iter().flatten() {
            if let Some(n) = remaining.get_mut(child) {
                *n -= 1;
                if *n == 0 {
                    ready.push(child);
                }
            }
        }
    }
    safe
}

fn closure(
    edges: &HashMap<String, HashSet<String>>,
    roots: impl IntoIterator<Item = String>,
) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut stack: Vec<_> = roots.into_iter().collect();
    while let Some(u) = stack.pop() {
        if seen.insert(u.clone()) {
            if let Some(parents) = edges.get(&u) {
                stack.extend(parents.iter().cloned());
            }
        }
    }
    seen
}
