//! How an operation reaches the API: over HTTP from the CLI, and through the
//! daemon's own router from the MCP server.

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::BoxFuture;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

/// One API call.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    /// The path, with every segment already percent-encoded.
    pub path: String,
    pub query: Vec<(&'static str, String)>,
    pub body: Option<Value>,
    /// Sent as `Idempotency-Key`, so a retried call runs once.
    pub idempotency_key: Option<String>,
    /// What the call is for, such as "build lookup". Failures name it.
    pub what: &'static str,
}

impl Request {
    /// `segments` are encoded, so a name with a slash stays one segment.
    pub fn new(method: Method, segments: &[&str], what: &'static str) -> Self {
        let path = segments.iter().fold(String::new(), |path, segment| {
            path + "/" + &urlencoding::encode(segment)
        });
        Self {
            method,
            path,
            query: Vec::new(),
            body: None,
            idempotency_key: None,
            what,
        }
    }

    pub fn get(segments: &[&str], what: &'static str) -> Self {
        Self::new(Method::Get, segments, what)
    }

    pub fn post(segments: &[&str], what: &'static str) -> Self {
        Self::new(Method::Post, segments, what)
    }

    #[must_use]
    pub fn body(mut self, body: &impl serde::Serialize) -> Self {
        self.body = serde_json::to_value(body).ok();
        self
    }

    /// Makes a retry of the same call run once.
    #[must_use]
    pub fn once(mut self, key: Option<&str>) -> Self {
        self.idempotency_key = key.map(str::to_string);
        self
    }

    /// Adds a query parameter when there is a value for it.
    #[must_use]
    pub fn maybe(self, name: &'static str, value: Option<impl ToString>) -> Self {
        match value {
            Some(value) => self.query(name, value),
            None => self,
        }
    }

    #[must_use]
    pub fn query(mut self, name: &'static str, value: impl ToString) -> Self {
        self.query.push((name, value.to_string()));
        self
    }

    /// The path with its query string.
    pub fn target(&self) -> String {
        let mut target = self.path.clone();
        for (at, (name, value)) in self.query.iter().enumerate() {
            target.push(if at == 0 { '?' } else { '&' });
            target.push_str(name);
            target.push('=');
            target.push_str(&urlencoding::encode(value));
        }
        target
    }
}

/// Why an operation failed. For a refused API call, in the API's own words.
#[derive(Debug)]
pub struct OpError {
    pub status: Option<u16>,
    pub code: String,
    pub message: String,
    pub hint: Option<String>,
    /// Whether the same call may work later. `None` when nobody said.
    pub retryable: Option<bool>,
    /// The ability the caller's token would need.
    pub needs_ability: Option<oore_contract::TokenAbility>,
    /// The call waits for a person: the API answered 202 with this approval
    /// request ("ask a person first").
    pub approval: Option<Value>,
    /// What the front end's own client reported, for it to take back.
    pub cause: Option<anyhow::Error>,
}

impl OpError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: None,
            code: code.into(),
            message: message.into(),
            hint: None,
            retryable: None,
            needs_ability: None,
            approval: None,
            cause: None,
        }
    }

    /// Nothing has the name or ID that was given.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }

    /// Says what to do about it. `[list_apps]` stands for that operation,
    /// and reads as a command in the CLI and as a tool over MCP.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    fn is_missing(&self) -> bool {
        matches!(self.status, Some(404 | 405))
    }
}

/// One server-sent event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServerEvent {
    pub event: String,
    pub data: String,
    pub id: Option<String>,
}

/// A live stream of events; `None` when it ends or breaks.
pub trait Events: Send {
    fn next(&mut self) -> BoxFuture<'_, Option<ServerEvent>>;
}

pub trait Api: Send + Sync {
    /// Sends a call with the caller's own credentials. An empty answer is
    /// `null`.
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Value, OpError>>;

    /// Opens an event stream, resuming after `last_event`. `None` when it
    /// cannot be opened, or when this client does not follow streams.
    fn events(
        &self,
        request: Request,
        last_event: Option<i64>,
    ) -> BoxFuture<'_, Option<Box<dyn Events>>> {
        let _ = (request, last_event);
        Box::pin(std::future::ready(None))
    }
}

impl dyn Api + '_ {
    pub async fn read<T: DeserializeOwned>(&self, request: Request) -> Result<T, OpError> {
        let what = request.what;
        let answer = self.send(request).await?;
        serde_json::from_value(answer).map_err(|error| {
            OpError::new(
                "failed",
                format!("failed to parse the {what} response: {error}"),
            )
        })
    }

    /// Like `read`, but `None` on a 404 or 405, for an endpoint an older
    /// daemon does not have yet.
    pub async fn read_if_supported<T: DeserializeOwned>(
        &self,
        request: Request,
    ) -> Result<Option<T>, OpError> {
        match self.read(request).await {
            Ok(answer) => Ok(Some(answer)),
            Err(error) if error.is_missing() => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_and_query_values_are_encoded() {
        let request = Request::get(&["v1", "projects", "a/b c"], "app lookup")
            .query("search", "x&y")
            .query("limit", 5);
        assert_eq!(
            request.target(),
            "/v1/projects/a%2Fb%20c?search=x%26y&limit=5"
        );
    }
}
