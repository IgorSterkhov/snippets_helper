//! Bounded MCP request dispatcher for the app-owned authenticated connection.
//! No sockets or GUI commands are opened by this module.
use super::{dispatch::CommittedChange, permissions, read, service, write, AgentError, RecordKind, RecordRef, WriteResult};
use crate::db::DbState;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

pub(super) const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_RESULT_JSON_BYTES: usize = 128 * 1024;
const LATEST: &str = "2025-11-25";
// 2025-03-26 required batch reception; this one-frame dispatcher does not
// negotiate that version. Later revisions removed batching.
const SUPPORTED: &[&str] = &[LATEST, "2025-06-18", "2024-11-05"];

enum Phase {
    New,
    AwaitingInitialized(&'static str),
    Ready(&'static str),
}

pub(super) struct Peer {
    session: permissions::Session,
    phase: Phase,
    accepting: Option<Arc<AtomicBool>>,
    closing: Option<Arc<AtomicBool>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Initialize {
    protocol_version: String,
    #[serde(rename = "capabilities")]
    _capabilities: Map<String, Value>,
    client_info: ClientInfo,
}

#[derive(Deserialize)]
struct ClientInfo {
    name: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCall {
    name: String,
    #[serde(default)]
    arguments: Map<String, Value>,
    #[serde(rename = "_meta")]
    _meta: Option<Map<String, Value>>,
}

impl Peer {
    pub fn from_session(session: permissions::Session) -> Self {
        Self {
            session,
            phase: Phase::New,
            accepting: None,
            closing: None,
        }
    }

    pub fn with_liveness(mut self, accepting: Arc<AtomicBool>, closing: Arc<AtomicBool>) -> Self {
        self.accepting = Some(accepting);
        self.closing = Some(closing);
        self
    }

    fn is_live(&self) -> bool {
        self.accepting.as_ref().is_none_or(|accepting| accepting.load(Ordering::Acquire))
            && self.closing.as_ref().is_none_or(|closing| !closing.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub fn authenticate(db: &DbState, secret: &str) -> Result<Self, AgentError> {
        Ok(Self::from_session(permissions::authenticate(
            &db.lock_recover(),
            secret,
        )?))
    }

    /// `None` is a notification (no JSON-RPC reply). The caller must bound I/O
    /// before allocating the incoming frame and must not log request data.
    pub fn handle(&mut self, db: &DbState, frame: &[u8]) -> Option<Value> {
        self.handle_request(db, frame, None::<fn(CommittedChange)>)
    }

    /// Explicit opt-in for the IPC blocking worker: dispatch a fresh commit
    /// synchronously, after unlocking and before sending or awaiting a reply.
    /// Do not install a no-op handler or tie dispatch to connection lifetime.
    pub fn handle_with_commit(
        &mut self,
        db: &DbState,
        frame: &[u8],
        on_commit: impl FnOnce(CommittedChange),
    ) -> Option<Value> {
        self.handle_request(db, frame, Some(on_commit))
    }

    fn handle_request(
        &mut self,
        db: &DbState,
        frame: &[u8],
        on_commit: Option<impl FnOnce(CommittedChange)>,
    ) -> Option<Value> {
        if frame.len() > MAX_FRAME_BYTES {
            return Some(error(
                Value::Null,
                -32600,
                "Request frame exceeds the limit",
            ));
        }
        let value: Value = match serde_json::from_slice(frame) {
            Ok(value) => value,
            Err(_) => return Some(error(Value::Null, -32700, "Parse error")),
        };
        let Some(request) = value.as_object() else {
            return Some(error(Value::Null, -32600, "Invalid request"));
        };
        let id = match request.get("id") {
            Some(id)
                if id.is_i64() || id.is_u64() || id.as_str().is_some_and(|s| s.len() <= 256) =>
            {
                Some(id.clone())
            }
            Some(_) => return Some(error(Value::Null, -32600, "Invalid request ID")),
            None => None,
        };
        if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || !request.contains_key("method")
        {
            return Some(error(id.unwrap_or(Value::Null), -32600, "Invalid request"));
        }
        let Some(method) = request["method"].as_str() else {
            return Some(error(id.unwrap_or(Value::Null), -32600, "Invalid request"));
        };
        let mut conn = db.lock_recover();
        if !self.is_live() {
            return id.map(|id| error(id, -32001, "MCP endpoint is closing"));
        }
        let tx = match conn.transaction() {
            Ok(tx) => tx,
            Err(_) => return id.map(|id| error(id, -32603, "Unable to read local data")),
        };
        let policy = match permissions::resolve_read(&tx, &self.session) {
            Ok(policy) => policy,
            Err(_) => return id.map(|id| error(id, -32001, "MCP session is not authorized")),
        };
        let params = request.get("params");
        let Some(id) = id else {
            if method == "notifications/initialized" && empty_params(params) {
                if let Phase::AwaitingInitialized(version) = self.phase {
                    self.phase = Phase::Ready(version);
                }
            }
            return None;
        };
        Some(match method {
            "initialize" if matches!(self.phase, Phase::New) => match params
                .cloned()
                .and_then(|p| serde_json::from_value::<Initialize>(p).ok())
            {
                Some(p)
                    if !p.client_info.name.is_empty()
                        && !p.client_info.version.is_empty()
                        && !p.protocol_version.is_empty() =>
                {
                    let version = SUPPORTED
                        .iter()
                        .copied()
                        .find(|v| *v == p.protocol_version)
                        .unwrap_or(LATEST);
                    self.phase = Phase::AwaitingInitialized(version);
                    success(
                        id,
                        json!({"protocolVersion":version,"capabilities":{"tools":{}},
                        "serverInfo":{"name":"keyboard-helper","version":env!("CARGO_PKG_VERSION")}}),
                    )
                }
                _ => invalid_params(id),
            },
            "initialize" => error(id, -32600, "Already initialized"),
            "ping" if empty_params(params) => success(id, json!({})),
            "ping" => invalid_params(id),
            "tools/list" | "tools/call" if !matches!(self.phase, Phase::Ready(_)) => {
                error(id, -32002, "MCP initialization required")
            }
            "tools/list" if empty_params(params) => {
                let mut tools = read::tools();
                if on_commit.is_some() && permissions::trusted_writes_allowed(&tx, &self.session) {
                    tools.push(write::tool());
                }
                success(id, json!({"tools":tools}))
            }
            "tools/list" => invalid_params(id),
            "tools/call" => {
                let Phase::Ready(version) = self.phase else {
                    unreachable!()
                };
                let Some(call) = params
                    .cloned()
                    .and_then(|p| serde_json::from_value::<ToolCall>(p).ok())
                else {
                    return Some(invalid_params(id));
                };
                if call.name == write::NAME {
                    let Some(on_commit) =
                        on_commit.filter(|_| permissions::trusted_writes_allowed(&tx, &self.session))
                    else {
                        return Some(invalid_params(id));
                    };
                    let group = match write::parse(call.arguments) {
                        Ok(group) => group,
                        Err(e) => return Some(success(id, tool_result(Err(e), version))),
                    };
                    // The service owns both write authorization transactions.
                    drop(tx);
                    let prepared = service::apply_group_with_backup(
                        &mut conn,
                        &group,
                        |tx| {
                            if !self.is_live() {
                                return Err(AgentError::new("unauthorized", "MCP endpoint is closing"));
                            }
                            permissions::resolve_write(tx, &self.session)
                        },
                        |result| prepare_write_response(&id, version, result),
                    );
                    drop(conn);
                    return Some(match prepared {
                        Ok((reply, committed)) => {
                            if let Some(committed) = committed {
                                on_commit(committed);
                            }
                            reply
                        }
                        Err(e) if e.code == "unauthorized" => {
                            error(id, -32001, "MCP session is not authorized")
                        }
                        Err(e) => {
                            // Local backup diagnostics can contain private paths.
                            let e = if e.code == "backup" {
                                AgentError::new(
                                    "backup",
                                    "Required recovery backup could not be verified",
                                )
                            } else {
                                e
                            };
                            success(id, tool_result(Err(e), version))
                        }
                    });
                }
                match read::Call::parse(&call.name, Value::Object(call.arguments)) {
                    Ok(Some(call)) => success(id, tool_result(call.execute(&tx, &policy), version)),
                    Ok(None) => invalid_params(id),
                    Err(()) => success(
                        id,
                        tool_result(
                            Err(AgentError::new("invalid", "Invalid tool arguments")),
                            version,
                        ),
                    ),
                }
            }
            _ => error(id, -32601, "Method not found"),
        })
    }
}

fn prepare_write_response(
    id: &Value,
    version: &str,
    result: WriteResult,
) -> Result<(Value, Option<CommittedChange>), AgentError> {
    let mut seen = BTreeSet::new();
    let mut records = Vec::new();
    for record in &result.records {
        if seen.insert(&record.target) {
            records.push(json!({"target":record.target,"revision":record.revision}));
        }
    }
    let value = json!({
        "operation_id": result.operation_id,
        "records": records,
        "replayed": result.replayed
    });
    let too_large =
        || AgentError::new("result_too_large", "Write receipt exceeds the MCP response limit");
    let text = value.to_string();
    if text.len() > MAX_RESULT_JSON_BYTES {
        return Err(too_large());
    }
    let reply = success(id.clone(), pack_tool_result(value, text, false, version));
    if serde_json::to_vec(&reply)?.len() > MAX_FRAME_BYTES {
        return Err(too_large());
    }

    let committed = if result.replayed {
        None
    } else {
        // A child mutation also changes its parent's aggregate revision.
        // Receipt rows are direct targets; local invalidation includes parents.
        let mut targets = seen.into_iter().cloned().collect::<BTreeSet<_>>();
        for record in &result.records {
            if matches!(
                record.target.kind,
                RecordKind::Checkbox | RecordKind::TaskLink
            ) {
                let uuid = record.fields["task_uuid"].as_str().ok_or_else(|| {
                    AgentError::new("storage", "Cannot identify changed record relation")
                })?;
                targets.insert(RecordRef {
                    kind: RecordKind::Task,
                    uuid: uuid.to_owned(),
                });
            }
        }
        Some(CommittedChange {
            operation_id: result.operation_id,
            targets: targets.into_iter().collect(),
        })
    };
    Ok((reply, committed))
}

fn empty_params(params: Option<&Value>) -> bool {
    params.is_none_or(|p| {
        p.as_object()
            .is_some_and(|p| p.iter().all(|(k, v)| k == "_meta" && v.is_object()))
    })
}

fn success(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
fn invalid_params(id: Value) -> Value {
    error(id, -32602, "Invalid parameters or unknown tool")
}

fn tool_result(result: Result<Value, AgentError>, version: &str) -> Value {
    let (value, text, failed) = match result {
        Ok(value) => {
            let text = value.to_string();
            if text.len() <= MAX_RESULT_JSON_BYTES {
                (value, text, false)
            } else {
                let err = json!({"code":"result_too_large","message":"Record exceeds the MCP response limit"});
                let text = err.to_string();
                (err, text, true)
            }
        }
        Err(e) => {
            let err = json!(e);
            let text = err.to_string();
            (err, text, true)
        }
    };
    pack_tool_result(value, text, failed, version)
}

fn pack_tool_result(value: Value, text: String, failed: bool, version: &str) -> Value {
    let mut result = json!({"content":[{"type":"text","text":text}],"isError":failed});
    if matches!(version, "2025-06-18" | LATEST) {
        result["structuredContent"] = value;
    }
    result
}
