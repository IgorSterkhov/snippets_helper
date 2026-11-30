//! A bounded fresh read. Only explicit rechecked acceptance can change the
//! selected local row. Neither path pushes, publishes or advances the cursor.
use super::{comparison, coordinator::Transport, session::Session};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{sync::Mutex, time::Duration};

const ME: &str = "/v1/auth/me";
const PULL: &str = "/v1/sync/pull";
pub(crate) const CONTEXT: &str = "Comparison context changed; refresh the saved list.";
const INVALID: &str = "The server did not return a usable comparison.";
const BIG: &str = "Server response is too large for a fresh comparison. Nothing was changed.";
const LOCAL: &str = "The selected local record is unavailable for comparison.";
const STORAGE: &str = "Cannot read the local comparison.";
const ACCOUNT_LIMIT: usize = 8 * 1024 * 1024;
static ACTIVE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

struct Reader<'a> {
    client: reqwest::Client,
    session: &'a Session,
}
impl Transport for Reader<'_> {
    async fn request(&self, path: &'static str, body: Option<Value>) -> Result<Value, String> {
        let url = format!("{}{path}", self.session.api_url.trim_end_matches('/'));
        let (req, cap) = match (path, body) {
            (ME, None) => (
                self.client.get(url).timeout(Duration::from_secs(10)),
                16 * 1024,
            ),
            (PULL, Some(b)) if b == json!({"last_sync_at":null}) => {
                (self.client.post(url).json(&b), ACCOUNT_LIMIT)
            }
            _ => return Err(INVALID.into()),
        };
        let response = req
            .bearer_auth(&self.session.api_key)
            .send()
            .await
            .map_err(|_| "Server unreachable; the comparison was not refreshed.")?;
        read_response(response, cap).await
    }
}
async fn read_response(mut response: reqwest::Response, cap: usize) -> Result<Value, String> {
    if !response.status().is_success() {
        return Err(format!(
            "Comparison request failed (HTTP {}).",
            response.status().as_u16()
        ));
    }
    if response.content_length().is_some_and(|n| n > cap as u64) {
        return Err(BIG.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Comparison download was interrupted.")?
    {
        append_bounded(&mut bytes, &chunk, cap)?;
    }
    // Guard pathological arrays of tiny values as well as large strings.
    // Punctuation inside ordinary note text does not consume the budget.
    let (mut quoted, mut escaped, mut tokens) = (false, false, 0usize);
    for b in &bytes {
        if quoted && escaped {
            escaped = false;
        } else if quoted && *b == b'\\' {
            escaped = true;
        } else if *b == b'"' {
            quoted = !quoted;
        } else if !quoted && matches!(b, b',' | b'[' | b'{') {
            tokens += 1;
            if tokens > 200_000 {
                return Err(BIG.into());
            }
        }
    }
    serde_json::from_slice(&bytes).map_err(|_| INVALID.into())
}

fn append_bounded(data: &mut Vec<u8>, chunk: &[u8], limit: usize) -> Result<(), String> {
    if chunk.len() > limit.saturating_sub(data.len()) {
        return Err(BIG.into());
    }
    data.extend_from_slice(chunk);
    Ok(())
}

fn transaction<T>(
    db: &Mutex<Connection>,
    f: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    scoped_tx(db, false, f)
}
fn scoped_tx<T>(
    db: &Mutex<Connection>,
    write: bool,
    f: impl FnOnce(&Connection) -> Result<T, String>,
) -> Result<T, String> {
    let mut c = db.lock().unwrap_or_else(|p| p.into_inner());
    let tx = c
        .transaction_with_behavior(if write {
            rusqlite::TransactionBehavior::Immediate
        } else {
            rusqlite::TransactionBehavior::Deferred
        })
        .map_err(|_| STORAGE)?;
    let value = f(&tx)?;
    tx.commit().map_err(|_| STORAGE)?;
    Ok(value)
}

#[derive(PartialEq, Eq)]
struct Target {
    kind: String,
    uuid: String,
    account: String,
    local_id: i64,
}
fn target(c: &Connection, s: &Session, id: i64, context: &str) -> Result<Target, String> {
    s.check(c).map_err(|_| CONTEXT)?;
    let (account, epoch) = comparison::verified(c, s).map_err(|_| CONTEXT)?;
    if epoch != context {
        return Err(CONTEXT.into());
    }
    let (kind,u):(String,String)=c.query_row("SELECT c.kind,c.record_uuid FROM sync_comparisons c JOIN sync_comparison_holds h ON h.comparison_id=c.id WHERE c.id=?1 AND c.scope=?2",
        params![id,comparison::scope(s,&account)],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(|_|STORAGE)?.ok_or(CONTEXT)?;
    let sql = match kind.as_str() {
        "notes" => "SELECT min(id),min(user_id),count(*) FROM notes WHERE uuid=?1 HAVING min(sync_status) IN ('pending','synced','deleted')",
        "shortcuts" => "SELECT min(id),min(user_id),count(*) FROM shortcuts WHERE uuid=?1 HAVING min(sync_status) IN ('pending','synced','deleted')",
        _ => return Err(CONTEXT.into()),
    };
    let (local_id, owner, count): (Option<i64>, Option<String>, i64) = c
        .query_row(sql, [&u], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .map_err(|_| STORAGE)?
        .ok_or(CONTEXT)?;
    if count != 1 || owner.as_deref() != Some(&account) {
        return Err(CONTEXT.into());
    }
    crate::agent::verify_sync_owner(c, &kind, &u, &account).map_err(|_| CONTEXT)?;
    let local_id = local_id.ok_or(CONTEXT)?;
    if kind == "notes" {
        let folder: i64 = c
            .query_row("SELECT folder_id FROM notes WHERE id=?1", [local_id], |r| {
                r.get(0)
            })
            .map_err(|_| CONTEXT)?;
        super::resolution::folder_chain(c, folder, &account).map_err(|_| CONTEXT)?;
    }
    Ok(Target {
        kind,
        uuid: u,
        account,
        local_id,
    })
}

fn local_side(c: &Connection, t: &Target) -> Result<(&'static str, Value), String> {
    // CASE is lazy in SQLite. Only materialize JSON for this one selected
    // row, after bounding actual UTF-8 bytes rather than character counts.
    let (from, uuid, columns) = match t.kind.as_str() {
        "notes" => (
            "notes n JOIN note_folders f ON f.id=n.folder_id",
            "n.uuid",
            vec![
                ("title", "n.title"),
                ("content", "n.content"),
                ("folder_uuid", "f.uuid"),
                ("is_pinned", "n.is_pinned"),
                ("pinned_sort_order", "n.pinned_sort_order"),
                ("created_at", "n.created_at"),
                ("updated_at", "n.updated_at"),
                ("is_deleted", "(n.sync_status='deleted')"),
            ],
        ),
        "shortcuts" => (
            "shortcuts",
            "uuid",
            vec![
                ("name", "name"),
                ("value", "value"),
                ("description", "description"),
                ("links", "links"),
                ("obsidian_note", "obsidian_note"),
                ("is_pinned", "is_pinned"),
                ("pinned_sort_order", "pinned_sort_order"),
                ("updated_at", "updated_at"),
                ("is_deleted", "(sync_status='deleted')"),
            ],
        ),
        _ => return Err(LOCAL.into()),
    };
    let len = columns
        .iter()
        .map(|(_, v)| format!("coalesce(octet_length({v}),0)"))
        .collect::<Vec<_>>()
        .join("+");
    let fields = columns
        .iter()
        .map(|(k, v)| format!("'{k}',{v}"))
        .collect::<Vec<_>>()
        .join(",");
    let q = format!(
        "SELECT CASE WHEN {len}<=?2 THEN json_object({fields}) END FROM {from} WHERE {uuid}=?1"
    );
    let raw: Option<String> = c
        .query_row(&q, params![t.uuid, comparison::MAX_SNAPSHOT as i64], |r| {
            r.get(0)
        })
        .map_err(|_| LOCAL)?;
    match raw {
        Some(s) if s.len() <= comparison::MAX_SNAPSHOT => {
            Ok(("saved", serde_json::from_str(&s).map_err(|_| LOCAL)?))
        }
        _ => Ok(("oversize", Value::Null)),
    }
}

async fn check_account<T: Transport>(
    db: &Mutex<Connection>,
    s: &Session,
    t: &Target,
    id: i64,
    context: &str,
    net: &T,
) -> Result<(), String> {
    let me = net.request(ME, None).await?;
    let observed = me["user_id"]
        .as_str()
        .filter(|u| !u.is_empty() && u.trim() == *u)
        .ok_or(INVALID)?;
    let same = scoped_tx(db, observed != t.account, |c| {
        s.check(c).map_err(|_| CONTEXT)?;
        if comparison::verified(c, s).map_err(|_| CONTEXT)?.1 != context {
            return Err(CONTEXT.into());
        }
        if observed != t.account {
            // Positive new identity invalidates old offline reads, even if
            // the user reopens the window. Never erase history on timeout.
            comparison::witness(c, s, observed, Some(context)).map_err(|_| CONTEXT)?;
            return Ok(false);
        }
        if target(c, s, id, context)? != *t {
            return Err(CONTEXT.into());
        }
        Ok(true)
    })?;
    if !same {
        return Err(CONTEXT.into());
    }
    Ok(())
}

async fn execute_inner<T: Transport>(
    db: &Mutex<Connection>,
    s: &Session,
    id: i64,
    context: &str,
    net: &T,
    accept: Option<&str>,
) -> Result<Value, String> {
    let selected = transaction(db, |c| target(c, s, id, context))?;
    check_account(db, s, &selected, id, context, net).await?;
    let page = net
        .request(PULL, Some(json!({"last_sync_at":null})))
        .await?;
    transaction(db, |c| {
        if target(c, s, id, context)? == selected {
            Ok(())
        } else {
            Err(CONTEXT.into())
        }
    })?;
    let changes = page["changes"].as_object().ok_or(INVALID)?;
    if page["server_time"]
        .as_str()
        .is_none_or(|v| v.trim().is_empty())
    {
        return Err(INVALID.into());
    }
    comparison::validate_page(changes, &selected.account).map_err(|_| INVALID)?;
    let row = changes
        .get(&selected.kind)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|r| r["uuid"].as_str() == Some(&selected.uuid));
    let deleted = row.and_then(|r| r["is_deleted"].as_bool());
    let (remote_status, remote) = if let Some(r) = row {
        if !r["is_deleted"].is_boolean() {
            return Err(INVALID.into());
        }
        let (status, text) =
            comparison::snapshot(r, comparison::fields(&selected.kind).ok_or(INVALID)?)?;
        let value = match text {
            Some(s) => serde_json::from_str(&s).map_err(|_| INVALID)?,
            None => Value::Null,
        };
        (status, value)
    } else {
        ("not_returned", Value::Null)
    };
    let remote_at = chrono::Utc::now().to_rfc3339();
    check_account(db, s, &selected, id, context, net).await?;
    scoped_tx(db, accept.is_some(), |c| {
        if target(c, s, id, context)? != selected {
            return Err(CONTEXT.into());
        }
        let (local_status, local) = local_side(c, &selected)?;
        let candidate = super::resolution::proof(
            c,
            id,
            context,
            selected.local_id,
            &selected.kind,
            &selected.uuid,
            &selected.account,
            &local,
            &remote,
            &page,
        );
        if let Some(requested) = accept {
            return super::resolution::adopt(
                c,
                s,
                id,
                context,
                &selected.kind,
                &selected.uuid,
                &selected.account,
                &local,
                &remote,
                candidate.as_ref().ok().map(String::as_str),
                requested,
            );
        }
        Ok(
            json!({"id":id,"context":context,"kind":selected.kind,"record_uuid":selected.uuid,"paused":true,
            "remote_deleted":deleted,"proof":candidate.as_ref().ok(),"blocked":candidate.as_ref().err(),
            "local_status":local_status,"remote_status":remote_status,"local":local,"remote":remote,
            "local_at":chrono::Utc::now().to_rfc3339(),"remote_at":remote_at}),
        )
    })
}

async fn execute<T: Transport>(
    db: &Mutex<Connection>,
    s: &Session,
    id: i64,
    context: &str,
    net: &T,
    accept: Option<&str>,
) -> Result<Value, String> {
    let result = execute_inner(db, s, id, context, net, accept).await;
    if result.is_err() {
        transaction(db, |c| target(c, s, id, context).map(|_| ()))?;
    }
    result
}
pub(crate) async fn run(
    db: &Mutex<Connection>,
    computer: &str,
    id: i64,
    context: &str,
    accept: Option<&str>,
) -> Result<Value, String> {
    let _permit = ACTIVE
        .try_acquire()
        .map_err(|_| "A fresh comparison is already running.")?;
    let s = transaction(db, |c| {
        Session::capture(c, computer).map_err(|_| CONTEXT.to_owned())
    })?;
    let client =
        super::https_client_with_pem(&s.api_url, s.ca_pem.as_deref(), Duration::from_secs(30))
            .map_err(|_| "Cannot configure verified HTTPS for this comparison.")?;
    execute(
        db,
        &s,
        id,
        context,
        &Reader {
            client,
            session: &s,
        },
        accept,
    )
    .await
}

#[cfg(test)]
pub(super) async fn fetch_with<T: Transport>(
    db: &Mutex<Connection>,
    computer: &str,
    id: i64,
    context: &str,
    net: &T,
) -> Result<Value, String> {
    let s = transaction(db, |c| Session::capture(c, computer))?;
    execute(db, &s, id, context, net, None).await
}
#[cfg(test)]
pub(super) async fn accept_with<T: Transport>(
    db: &Mutex<Connection>,
    computer: &str,
    id: i64,
    context: &str,
    proof: &str,
    net: &T,
) -> Result<Value, String> {
    let s = transaction(db, |c| Session::capture(c, computer))?;
    execute(db, &s, id, context, net, Some(proof)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn live_comparison_wire_limit_includes_all_chunks_and_hides_error_bodies() {
        let response = |status, chunks: Vec<&'static str>| -> reqwest::Response {
            let body = reqwest::Body::wrap_stream(futures_util::stream::iter(
                chunks.into_iter().map(Ok::<_, std::io::Error>),
            ));
            tauri::http::Response::builder()
                .status(status)
                .body(body)
                .unwrap()
                .into()
        };
        assert_eq!(
            read_response(response(200, vec!["[", "1", "]"]), 3)
                .await
                .unwrap(),
            json!([1])
        );
        assert_eq!(
            read_response(response(200, vec!["[", "12", "]"]), 3)
                .await
                .unwrap_err(),
            BIG
        );
        assert_eq!(
            read_response(response(200, vec!["private secret"]), 128)
                .await
                .unwrap_err(),
            INVALID
        );
        assert_eq!(
            read_response(response(403, vec!["private secret"]), 128)
                .await
                .unwrap_err(),
            "Comparison request failed (HTTP 403)."
        );
    }
}
