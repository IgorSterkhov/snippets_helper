//! Bounded MCP request dispatcher for the app-owned authenticated connection.
//! No sockets, GUI commands or mutation tools are opened by this module.
use super::{permissions, read, AgentError};
use crate::db::DbState;
use serde::Deserialize;
use serde_json::{json, Map, Value};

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
        }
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
            "tools/list" if empty_params(params) => success(id, json!({"tools":read::tools()})),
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
    let mut result = json!({"content":[{"type":"text","text":text}],"isError":failed});
    if matches!(version, "2025-06-18" | LATEST) {
        result["structuredContent"] = value;
    }
    result
}
