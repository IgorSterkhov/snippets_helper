//! Identify legacy ambiguous deletions from current rows, without assigning an
//! owner, resurrecting a folder, or inventing permission to delete old text.
use rusqlite::Connection;
use serde_json::Value;
use std::collections::HashSet;

#[derive(Default)]
pub(crate) struct HiddenNotes {
    folders: HashSet<String>,
    folder_ids: HashSet<i64>,
    ancestor_deletes: HashSet<String>,
    known_parent_ids: HashSet<i64>,
    ambiguous_wire_id: bool,
    pub notes: HashSet<String>,
}

impl HiddenNotes {
    pub fn load(conn: &Connection) -> rusqlite::Result<Self> {
        let mut query = conn.prepare(
            "WITH RECURSIVE tree(root,id) AS (
                SELECT f.id,f.id FROM note_folders f WHERE f.sync_status='deleted' OR
                    (f.parent_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM note_folders p WHERE p.id=f.parent_id))
                UNION SELECT t.root,f.id FROM note_folders f JOIN tree t ON f.parent_id=t.id
            ), unsafe_roots AS (
                SELECT DISTINCT t.root FROM tree t JOIN note_folders f ON f.id=t.id
                WHERE f.sync_status!='deleted' OR EXISTS
                    (SELECT 1 FROM notes n WHERE n.folder_id=t.id AND n.sync_status!='deleted')
            ), hidden(id) AS (SELECT DISTINCT id FROM tree WHERE root IN unsafe_roots),
            ancestors(id) AS (SELECT id FROM hidden UNION SELECT f.parent_id FROM note_folders f JOIN ancestors a ON f.id=a.id WHERE f.parent_id IS NOT NULL)
            SELECT 0,f.id,f.uuid FROM note_folders f WHERE f.id IN hidden
            UNION ALL SELECT 2,f.id,f.uuid FROM note_folders f WHERE f.id IN ancestors AND f.id NOT IN hidden
            UNION ALL SELECT 1,n.folder_id,n.uuid FROM notes n WHERE n.folder_id IN hidden
                 OR NOT EXISTS(SELECT 1 FROM note_folders f WHERE f.id=n.folder_id)")?;
        let mut hidden = Self::default();
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get(1)?;
            let uuid = row.get(2)?;
            match row.get::<_, i64>(0)? {
                2 => {
                    hidden.ancestor_deletes.insert(uuid);
                }
                1 => {
                    hidden.folder_ids.insert(id);
                    hidden.notes.insert(uuid);
                }
                _ => {
                    hidden.folder_ids.insert(id);
                    hidden.folders.insert(uuid);
                }
            }
        }
        if !hidden.is_empty() {
            hidden.known_parent_ids = conn
                .prepare("SELECT id FROM note_folders")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
        }
        Ok(hidden)
    }

    pub fn is_empty(&self) -> bool {
        self.folders.is_empty() && self.notes.is_empty()
    }

    pub fn contains(&self, table: &str, row: &Value) -> bool {
        let in_set =
            |key: &str, set: &HashSet<String>| row[key].as_str().is_some_and(|v| set.contains(v));
        match table {
            "notes" => {
                in_set("uuid", &self.notes)
                    || in_set("folder_uuid", &self.folders)
                    || (row["folder_uuid"].as_str().is_none()
                        && row["folder_id"].as_i64().is_some_and(|id| {
                            self.ambiguous_wire_id || self.folder_ids.contains(&id)
                        }))
            }
            "note_folders" => {
                in_set("uuid", &self.folders)
                    || in_set("parent_uuid", &self.folders)
                    || row["parent_id"]
                        .as_i64()
                        .is_some_and(|id| self.folder_ids.contains(&id))
                    || (row["is_deleted"] == true && in_set("uuid", &self.ancestor_deletes))
            }
            _ => false,
        }
    }

    /// A newly proposed child folder is not yet in SQLite. Exclude notes
    /// pointing at it from this very response, irrespective of row order.
    pub fn include_incoming_folders(&mut self, rows: &[Value]) {
        let wire_ids: HashSet<_> = rows.iter().filter_map(|r| r["id"].as_i64()).collect();
        while !self.is_empty() {
            let before = (
                self.folders.len(),
                self.folder_ids.len(),
                self.ambiguous_wire_id,
            );
            for row in rows {
                let unknown_parent = row["parent_uuid"].as_str().is_none()
                    && row["parent_id"].as_i64().is_some_and(|id| {
                        self.ambiguous_wire_id
                            || (!wire_ids.contains(&id) && !self.known_parent_ids.contains(&id))
                    });
                // A blocked destructive ancestor alone doesn't make all its
                // live descendants hidden. Only propagate actual membership.
                if unknown_parent
                    || row["uuid"]
                        .as_str()
                        .is_some_and(|u| self.folders.contains(u))
                    || row["parent_uuid"]
                        .as_str()
                        .is_some_and(|u| self.folders.contains(u))
                    || row["parent_id"]
                        .as_i64()
                        .is_some_and(|id| self.folder_ids.contains(&id))
                {
                    if let Some(u) = row["uuid"].as_str() {
                        self.folders.insert(u.into());
                    }
                    if let Some(id) = row["id"].as_i64() {
                        self.folder_ids.insert(id);
                    } else {
                        self.ambiguous_wire_id = true;
                    }
                }
            }
            if (
                self.folders.len(),
                self.folder_ids.len(),
                self.ambiguous_wire_id,
            ) == before
            {
                break;
            }
        }
    }
}
