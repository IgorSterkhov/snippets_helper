use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

#[derive(Deserialize)]
struct Wire {
    accepted_uuids: HashMap<String, Vec<String>>,
    rejected_uuids: HashMap<String, Vec<String>>,
    conflicts: Vec<Conflict>,
}

#[derive(Deserialize)]
struct Conflict {
    table: String,
    uuid: String,
    resolution: Option<String>,
    server_updated_at: Option<String>,
}

pub(super) struct Ack {
    accepted: HashMap<String, HashSet<String>>,
    pub conflicts: super::protection::Blocked,
}

impl Ack {
    /// Validate the entire response against the original POST before processing
    /// even one row. A missing result for a submitted identity is *not* an ACK.
    pub fn parse(sent: &Map<String, Value>, raw: &Value) -> Result<Self, String> {
        let invalid =
            || "Invalid sync push acknowledgement; local changes remain pending".to_string();
        let wire: Wire = serde_json::from_value(raw.clone()).map_err(|_| invalid())?;
        let count = wire.accepted_uuids.values().map(Vec::len).sum::<usize>();
        if raw.get("status").is_some_and(|v| v.as_str() != Some("ok"))
            || raw
                .get("accepted")
                .is_some_and(|v| v.as_u64() != Some(count as u64))
        {
            return Err(invalid());
        }
        let sent = super::protection::index(sent);
        let mut seen = HashSet::new();
        for (table, uuid) in wire
            .accepted_uuids
            .iter()
            .chain(&wire.rejected_uuids)
            .flat_map(|(t, ids)| ids.iter().map(move |id| (t, id)))
            .chain(wire.conflicts.iter().map(|c| (&c.table, &c.uuid)))
        {
            if !sent
                .get(table.as_str())
                .is_some_and(|rows| rows.contains_key(uuid.as_str()))
                || !seen.insert((table, uuid))
            {
                return Err(invalid());
            }
        }
        Ok(Self {
            // A legacy/unknown conflict still withholds acknowledgment but is
            // not by itself evidence of an observed server version.
            conflicts: wire
                .conflicts
                .into_iter()
                .filter(|c| {
                    c.resolution.as_deref() == Some("server_wins")
                        && c.server_updated_at
                            .as_deref()
                            .is_some_and(|s| crate::db::queries::parse_dt(s) != Default::default())
                })
                .map(|c| (c.table, c.uuid))
                .collect(),
            accepted: wire
                .accepted_uuids
                .into_iter()
                .map(|(t, ids)| (t, ids.into_iter().collect()))
                .collect(),
        })
    }

    pub fn accepted(&self, table: &str, uuid: &str) -> bool {
        self.accepted
            .get(table)
            .is_some_and(|rows| rows.contains(uuid))
    }
}
