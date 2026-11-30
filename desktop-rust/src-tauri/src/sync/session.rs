use crate::db::queries;
use rusqlite::{params, Connection, OptionalExtension};

// Deliberately no Debug: this captures the API secret and must never be logged.
#[derive(PartialEq, Eq)]
pub(super) struct Session {
    pub computer_id: String,
    pub api_url: String,
    pub api_key: String,
    ca_path: Option<String>,
    pub ca_pem: Option<Vec<u8>>,
    pub(super) profile: String,
    pub(super) generation: i64,
}

impl Session {
    /// Caller holds an immediate transaction as well as the application lock.
    pub fn capture(conn: &Connection, computer_id: &str) -> Result<Self, String> {
        let setting = |key| queries::get_setting(conn, computer_id, key).map_err(|e| e.to_string());
        let ca_path = setting("sync_ca_cert")?;
        Ok(Self {
            computer_id: computer_id.into(),
            api_url: setting("sync_api_url")?.ok_or("sync_api_url not configured")?,
            api_key: setting("sync_api_key")?.ok_or("sync_api_key not configured")?,
            ca_pem: super::read_ca(ca_path.as_deref())?,
            ca_path,
            profile: conn
                .query_row(
                    "SELECT profile_uuid FROM agent_local_profile WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?,
            generation: conn
                .query_row(
                    "SELECT generation FROM sync_session_generation WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?,
        })
    }

    pub fn check(&self, conn: &Connection) -> Result<(), String> {
        if Self::capture(conn, &self.computer_id)? != *self {
            return Err(
                "Sync session changed; old response discarded, retry synchronization".into(),
            );
        }
        Ok(())
    }

    pub fn cursor(
        &self,
        conn: &Connection,
        account: &str,
        full: bool,
    ) -> Result<Option<String>, String> {
        let context: Option<(String,String,i64)> = conn.query_row(
            "SELECT api_url,account_id,generation FROM sync_cursor_context WHERE computer_id=?1", [&self.computer_id],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(|e|e.to_string())?;
        if full || context != Some((self.api_url.clone(), account.into(), self.generation)) {
            return Ok(None);
        }
        queries::get_setting(conn, &self.computer_id, "last_sync_at")
            .map(|v| v.filter(|s| !s.is_empty()))
            .map_err(|e| e.to_string())
    }

    pub fn receipt_scope(&self, account: &str) -> String {
        serde_json::json!([
            self.profile,
            self.computer_id,
            self.api_url,
            self.generation,
            account
        ])
        .to_string()
    }

    pub fn save_context(&self, conn: &Connection, account: &str) -> Result<(), String> {
        conn.execute("INSERT INTO sync_cursor_context(computer_id,api_url,account_id,generation) VALUES(?1,?2,?3,?4)
            ON CONFLICT(computer_id) DO UPDATE SET api_url=excluded.api_url,account_id=excluded.account_id,generation=excluded.generation",
            params![self.computer_id,self.api_url,account,self.generation]).map_err(|e|e.to_string())?;
        Ok(())
    }
}
