//! What a tool call answers besides its result: an error, or that it waits
//! for a person.

use oore_contract::TokenAbility as Ability;
use oore_ops::OpError;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject};
use serde_json::{Value, json};

/// A tool failure, shown to the agent as the tool's result.
#[derive(Debug)]
pub struct ToolError {
    pub message: String,
    pub code: String,
    pub status: Option<u16>,
    pub hint: Option<String>,
    pub retryable: Option<bool>,
    /// What the token would have to be allowed.
    pub needs_ability: Option<Ability>,
    /// The call waits for a person's approval; not a failure.
    pub approval: Option<Value>,
}

impl ToolError {
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new("invalid_arguments", message, None, None)
    }

    fn new(
        code: &str,
        message: impl Into<String>,
        status: Option<u16>,
        hint: Option<&str>,
    ) -> Self {
        Self {
            message: message.into(),
            code: code.into(),
            status,
            hint: hint.map(Into::into),
            retryable: None,
            needs_ability: None,
            approval: None,
        }
    }

    pub fn admin_read_not_allowed() -> Self {
        Self {
            needs_ability: Some(Ability::ReadAdmin),
            ..Self::new(
                "admin_read_not_allowed",
                "This is admin data, and the token may not read it.",
                Some(403),
                Some(
                    "A person gives a token the read_admin ability when making it, or ticks it when connecting the app. Some of this data is also only for owners and admins.",
                ),
            )
        }
    }

    /// The tool is there, but not for a caller without `ability`.
    pub fn tool_not_allowed(tool: &str, ability: Ability) -> Self {
        Self {
            needs_ability: Some(ability),
            ..Self::new(
                "tool_not_allowed",
                format!(
                    "{tool} needs an API token that was given the {} ability. Nothing was done.",
                    ability.as_str()
                ),
                Some(403),
                Some(
                    "Ask a person for it. They choose what a token may do when making it, or when connecting the app.",
                ),
            )
        }
    }

    /// The tool is there, but the caller's role never gets it.
    pub fn role_not_allowed(tool: &str, role: &str) -> Self {
        Self::new(
            "insufficient_role",
            format!("{tool} is not for the {role} role. Nothing was done."),
            Some(403),
            Some("Ask the owner or an admin."),
        )
    }

    pub fn rate_limited() -> Self {
        Self {
            retryable: Some(true),
            ..Self::new(
                "rate_limited",
                "Too many tool calls in the last minute.",
                Some(429),
                Some("Wait a minute, then go on. To follow a build use wait_for_build."),
            )
        }
    }

    pub fn into_result(self) -> CallToolResult {
        if let Some(approval) = self.approval {
            let body = waiting_for_approval(&approval);
            let mut result = CallToolResult::success(vec![
                ContentBlock::text(body["next"].as_str().unwrap_or_default()),
                ContentBlock::text(body.to_string()),
            ]);
            result.structured_content = Some(body);
            return result;
        }
        let mut body = json!({"error": self.message, "code": self.code});
        if let Some(status) = self.status {
            body["status"] = json!(status);
        }
        if let Some(hint) = self.hint {
            body["hint"] = json!(hint);
        }
        if let Some(retryable) = self.retryable {
            body["retryable"] = json!(retryable);
        }
        if let Some(ability) = self.needs_ability {
            body["needs_ability"] = json!(ability);
        }
        // No structured content: it would have to match the success schema.
        CallToolResult::error(vec![ContentBlock::text(body.to_string())])
    }
}

impl From<OpError> for ToolError {
    fn from(error: OpError) -> Self {
        let hint = error.hint.or_else(|| match error.status {
            Some(401) => Some(
                "The token is missing, expired or revoked. Create a new API token in Oore.".into(),
            ),
            Some(403) => Some("This token or its owner may not do this.".into()),
            _ => None,
        });
        Self {
            message: error.message,
            code: error.code,
            status: error.status,
            hint: hint.map(|hint| oore_ops::name_operations(&hint, |meta| meta.tool.to_string())),
            retryable: error.retryable,
            needs_ability: error.needs_ability,
            approval: error.approval,
        }
    }
}

/// A call held for a person's approval ("ask a person first"), told to the
/// agent plainly. Not an error: the call runs once a person approves it.
/// `approval` is the API's 202 body, an `ApprovalRequest`.
fn waiting_for_approval(approval: &Value) -> Value {
    let get = |key: &str| approval.get(key).filter(|value| !value.is_null());
    let id = get("id").and_then(Value::as_str).unwrap_or("");
    let mut next =
        format!("Waiting for a person to approve. Nothing was done yet. Approval request {id}");
    if let Some(url) = get("url").and_then(Value::as_str) {
        next.push_str(&format!(", {url}"));
    }
    next.push_str(". Ask again with get_approval_request.");
    // Who asked is not repeated to the agent.
    let request: JsonObject = ["id", "status", "summary", "url", "expires_at"]
        .into_iter()
        .filter_map(|key| Some((key.to_string(), get(key)?.clone())))
        .collect();
    json!({
        "waiting_for_approval": true,
        "approval_request": request,
        "next": next,
    })
}

/// Any call that acts may be held for a person's approval ("ask a person
/// first"); its answer then has only the waiting fields, so none of the
/// tool's own fields can be required.
pub(super) fn allow_waiting(output: &mut JsonObject) {
    if let Some(Value::Object(properties)) = output.get_mut("properties") {
        properties.insert("waiting_for_approval".into(), json!({"type": "boolean"}));
        properties.insert("approval_request".into(), json!({"type": "object"}));
        properties
            .entry("next")
            .or_insert(json!({"type": "string"}));
    }
    output.insert("required".into(), json!([]));
}

/// What an agent is told when the API answers `status` with `body`, if the
/// call is held for a person's approval.
#[cfg(test)]
pub(super) fn waiting_for_approval_for_tests(status: u16, body: &Value) -> Option<Value> {
    super::client::held_for_approval(
        axum::http::StatusCode::from_u16(status).ok()?,
        &serde_json::to_vec(body).ok()?,
    )
    .map(|approval| waiting_for_approval(&approval))
}
