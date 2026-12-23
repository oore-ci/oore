//! Small versions of API answers. Agents pay for every token they read, so
//! tool results keep the fields that answer "what is it and what state is
//! it in", and leave out large ones such as `config_snapshot`.

use serde_json::{Map, Value, json};

/// Copies the named fields that are present and not null.
fn pick(source: &Value, fields: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for field in fields {
        if let Some(value) = source.get(*field)
            && !value.is_null()
        {
            out.insert((*field).to_string(), value.clone());
        }
    }
    out
}

/// An approval request: what waits, where to approve it, and once decided
/// the answer of the call.
pub fn approval(request: &Value) -> Value {
    Value::Object(pick(
        request,
        &[
            "id",
            "status",
            "summary",
            "ability",
            "method",
            "path",
            "url",
            "expires_at",
            "decided_by_email",
            "result",
        ],
    ))
}

pub fn release(release: &Value) -> Value {
    Value::Object(pick(
        release,
        &[
            "id",
            "project_id",
            "project_name",
            "platform",
            "store",
            "track",
            "environment_name",
            "state",
            "state_reason",
            "store_status",
            "store_error",
            "version_name",
            "version_code",
            "build_id",
            "build_number",
            "rollout_fraction",
            "next_fraction",
            "next_step_at",
            "awaiting_approval",
            "health",
            "crash_rate",
            "allowed_actions",
            "console_url",
            "updated_at",
        ],
    ))
}

pub fn tester_group(group: &Value) -> Value {
    let mut out = pick(group, &["id", "name"]);
    if let Some(members) = group.get("members").and_then(Value::as_array) {
        out.insert("member_count".into(), json!(members.len()));
    }
    Value::Object(out)
}
