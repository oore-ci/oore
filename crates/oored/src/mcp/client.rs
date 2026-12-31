//! Sends a tool's API calls through the daemon's own router.
//!
//! A tool never reads the database or checks permissions itself. It sends
//! the same request an API client would, with the caller's own
//! `Authorization` header, to the router the daemon serves. So every tool
//! runs the API handler's code and permission checks, token limits
//! included, and cannot drift from them.

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header};
use oore_ops::OpError;
use serde_json::Value;
use tower::ServiceExt;

/// The largest API response a tool reads. Bigger answers are cut off as an
/// error rather than read into memory.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Headers of the MCP request that are not passed on to the API: they
/// describe the MCP request's own body or protocol.
const DROPPED_HEADERS: &[&str] = &[
    "accept",
    "content-length",
    "content-type",
    "content-encoding",
    "transfer-encoding",
    "connection",
    "expect",
    "idempotency-key",
    "last-event-id",
    "mcp-protocol-version",
    "mcp-session-id",
    "mcp-method",
    "mcp-name",
];

fn failure(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> OpError {
    OpError {
        status: Some(status.as_u16()),
        ..OpError::new(code, message)
    }
}

fn internal(message: impl Into<String>) -> OpError {
    failure(StatusCode::INTERNAL_SERVER_ERROR, "mcp_internal", message)
}

/// The caller's view of the API, for one MCP request.
#[derive(Clone)]
pub struct ApiClient {
    router: Router,
    headers: HeaderMap,
    connect_info: Option<ConnectInfo<SocketAddr>>,
}

impl ApiClient {
    /// `headers` are the MCP request's headers. The caller's
    /// `Authorization`, `Host` and forwarding headers go on every API call.
    pub fn new(
        router: Router,
        incoming: &HeaderMap,
        connect_info: Option<ConnectInfo<SocketAddr>>,
    ) -> Self {
        let mut headers = HeaderMap::new();
        for (name, value) in incoming {
            if DROPPED_HEADERS.contains(&name.as_str()) {
                continue;
            }
            headers.append(name.clone(), value.clone());
        }
        Self {
            router,
            headers,
            connect_info,
        }
    }

    pub async fn get(&self, path: &str) -> Result<Value, OpError> {
        self.send(Method::GET, path, None, None).await
    }

    pub(super) async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        idempotency_key: Option<&str>,
    ) -> Result<Value, OpError> {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(headers) = builder.headers_mut() {
            headers.extend(self.headers.clone());
            headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
            if let Some(key) = idempotency_key {
                let value = HeaderValue::from_str(key).map_err(|_| {
                    failure(
                        StatusCode::BAD_REQUEST,
                        "invalid_idempotency_key",
                        "idempotency_key must be printable ASCII",
                    )
                })?;
                headers.insert(HeaderName::from_static("idempotency-key"), value);
            }
        }
        let request_body = match body {
            Some(value) => {
                if let Some(headers) = builder.headers_mut() {
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                }
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let mut request = builder
            .body(request_body)
            .map_err(|error| internal(format!("bad API request: {error}")))?;
        if let Some(info) = self.connect_info {
            request.extensions_mut().insert(info);
        }
        request.extensions_mut().insert(McpInternalCall);

        let response = match self.router.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
            .await
            .map_err(|_| internal("The API answer was too large to read."))?;

        if let Some(body) = held_for_approval(status, &bytes) {
            return Err(OpError {
                approval: Some(body),
                ..failure(
                    status,
                    "approval_required",
                    "Waiting for a person to approve this call",
                )
            });
        }
        if status.is_success() {
            if bytes.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_slice(&bytes)
                .map_err(|_| internal("The API answered with something other than JSON."));
        }

        let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
        let field = |name: &str| {
            parsed
                .as_ref()
                .and_then(|value| value.get(name))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let mut message = field("error").unwrap_or_else(|| {
            status
                .canonical_reason()
                .unwrap_or("Request failed")
                .to_string()
        });
        // Which of the inputs were refused, and why.
        for rejected in parsed
            .iter()
            .flat_map(|value| value["fields"].as_array().into_iter().flatten())
        {
            if let (Some(path), Some(why)) =
                (rejected["path"].as_str(), rejected["message"].as_str())
            {
                message.push_str(&format!("\n{path}: {why}"));
            }
        }
        let code = field("code").unwrap_or_else(|| default_code(status).to_string());
        Err(OpError {
            retryable: parsed
                .as_ref()
                .and_then(|value| value["retryable"].as_bool()),
            needs_ability: field("needs_ability").and_then(|ability| ability.parse().ok()),
            hint: field("hint").or_else(|| field("details")),
            ..failure(status, code, message)
        })
    }
}

fn default_code(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not_found",
        405 => "method_not_allowed",
        409 => "conflict",
        429 => "rate_limited",
        _ => "request_failed",
    }
}

/// The approval request in a 202 answer, when the call was held for a
/// person's approval ("ask a person first"). Other 202 answers, such as an
/// accepted release action, are ordinary successes.
pub(super) fn held_for_approval(status: StatusCode, bytes: &[u8]) -> Option<Value> {
    if status != StatusCode::ACCEPTED {
        return None;
    }
    let body: Value = serde_json::from_slice(bytes).ok()?;
    (body.get("token_id").is_some() && body.get("ability").is_some()).then_some(body)
}

/// Marks an API call made by an MCP tool. Extensions never come from the
/// wire, so only the daemon can set it. Tokens issued to MCP clients
/// (`TokenGrant::mcp_only`) are accepted on the API only with it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct McpInternalCall;
