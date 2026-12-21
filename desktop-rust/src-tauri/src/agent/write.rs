//! Wire contract for the single trusted MCP write tool.
use super::{history, store, AgentError, RecordKind, WriteGroup};
use serde_json::{json, Map, Value};

pub(super) const NAME: &str = "apply_changes";

pub(super) fn parse(args: Map<String, Value>) -> Result<WriteGroup, AgentError> {
    let request: WriteGroup = serde_json::from_value(Value::Object(args))?;
    for mutation in &request.mutations {
        store::validate_write_patch(mutation)?;
    }
    Ok(request)
}

pub(super) fn tool() -> Value {
    let mut variants = Vec::new();
    for kind in [
        RecordKind::Note,
        RecordKind::Snippet,
        RecordKind::Task,
        RecordKind::Checkbox,
        RecordKind::TaskLink,
    ] {
        for create in [true, false] {
            let mut required = vec!["target", "create", "fields"];
            let revision = if create {
                json!({"type":"null"})
            } else {
                required.push("expected_revision");
                json!({"type":"string","minLength":1,"description":"Exact revision from get_record"})
            };
            variants.push(json!({
                "type":"object","additionalProperties":false,"required":required,
                "properties":{
                    "target":{"type":"object","additionalProperties":false,"required":["kind","uuid"],
                        "properties":{"kind":{"const":kind},"uuid":store::uuid_schema()}},
                    "create":{"type":"boolean","const":create},
                    "expected_revision":revision,
                    "fields":store::write_fields_schema(kind, create)
                }
            }));
        }
    }
    json!({
        "name":NAME,
        "description":"Atomically create or edit permitted notes, snippets, tasks, checklist items or task links. Use a fresh request UUID for a new group and the same UUID and payload to retry. At most 20 mutations and 1 MiB per group.",
        "annotations":{"readOnlyHint":false,"destructiveHint":true,"idempotentHint":true},
        "inputSchema":{
            "type":"object","additionalProperties":false,"required":["request_id","label","mutations"],
            "properties":{
                "request_id":store::uuid_schema(),
                "label":{"type":"string","description":"Human-readable activity journal label"},
                "mutations":{"type":"array","minItems":1,"maxItems":history::MAX_MUTATIONS,"items":{"oneOf":variants}}
            }
        }
    })
}
