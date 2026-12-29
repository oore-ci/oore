//! What every GitLab endpoint shares: how parameters arrive, how errors
//! look and how lists are paged, as in <https://docs.gitlab.com/api/rest/>.

use std::collections::HashMap;

use axum::body::Body;
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::common::json;

/// A handler's answer. A refusal is a whole answer too.
pub(crate) type Reply = Result<Response, Response>;

pub(crate) fn done(reply: Reply) -> Response {
    reply.unwrap_or_else(|refusal| refusal)
}

/// `{"message": "404 Project Not Found"}`.
pub(crate) fn not_found(what: &str) -> Response {
    json(404, json!({ "message": format!("404 {what} Not Found") }))
}

pub(crate) fn message(status: u16, message: &str) -> Response {
    json(status, json!({ "message": message }))
}

pub(crate) fn forbidden() -> Response {
    message(403, "403 Forbidden")
}

pub(crate) fn unauthorized() -> Response {
    message(401, "401 Unauthorized")
}

/// A parameter the request had to carry and did not, or carried wrongly.
/// The API answers these with `{"error": "<name> is missing"}`; the status
/// code page shows a `message` of the same meaning as an example.
pub(crate) fn bad_parameter(problem: &str) -> Response {
    json(400, json!({ "error": problem }))
}

/// `{"message": {"<field>": ["<problem>"]}}`, the shape of a failed
/// validation.
pub(crate) fn invalid(field: &str, problem: &str) -> Response {
    json(400, json!({ "message": { field: [problem] } }))
}

pub(crate) fn text(status: u16, content_type: &str, body: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    set(&mut response, "content-type", content_type);
    response
}

pub(crate) fn set(response: &mut Response, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::try_from(value) {
        response.headers_mut().insert(name, value);
    }
}

pub(crate) fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// The pairs of a query string or a form body.
pub(crate) fn pairs(encoded: &str) -> Vec<(String, String)> {
    reqwest::Url::parse(&format!("http://stand-in/?{encoded}"))
        .map(|url| url.query_pairs().into_owned().collect())
        .unwrap_or_default()
}

/// One request: its parameters from the query string and from the body
/// (JSON or a form), which GitLab treats alike.
pub(crate) struct Call {
    pub method: Method,
    pub headers: HeaderMap,
    pub path: String,
    pub query: Vec<(String, String)>,
    params: HashMap<String, Value>,
}

impl<S: Send + Sync> FromRequest<S> for Call {
    type Rejection = Response;

    async fn from_request(request: Request, _: &S) -> Result<Self, Response> {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX)
            .await
            .map_err(|_| message(400, "400 Bad request"))?;
        let query = pairs(parts.uri.query().unwrap_or_default());
        let mut params: HashMap<String, Value> = query
            .iter()
            .map(|(name, value)| (name.clone(), json!(value)))
            .collect();
        let content_type = parts
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if content_type.contains("json") {
            if !body.is_empty() {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(Value::Object(fields)) => params.extend(fields),
                    _ => return Err(message(400, "400 Bad request")),
                }
            }
        } else if !body.is_empty() {
            let form = String::from_utf8_lossy(&body);
            params.extend(pairs(&form).into_iter().map(|(k, v)| (k, json!(v))));
        }
        Ok(Self {
            method: parts.method,
            headers: parts.headers,
            // The path as the client sent it, `/api/v4` included, for the
            // links of a paged answer.
            path: parts
                .extensions
                .get::<axum::extract::OriginalUri>()
                .map_or_else(|| parts.uri.path(), |original| original.path())
                .to_string(),
            query,
            params,
        })
    }
}

impl Call {
    pub fn has(&self, name: &str) -> bool {
        self.params.contains_key(name)
    }

    pub fn text(&self, name: &str) -> Option<String> {
        match self.params.get(name)? {
            Value::String(text) => Some(text.clone()),
            Value::Null => None,
            other => Some(other.to_string()),
        }
    }

    pub fn flag(&self, name: &str) -> Option<bool> {
        match self.params.get(name)? {
            Value::Bool(flag) => Some(*flag),
            Value::String(text) => Some(matches!(text.as_str(), "true" | "1" | "yes")),
            Value::Number(number) => Some(number.as_i64() == Some(1)),
            _ => None,
        }
    }

    pub fn number(&self, name: &str) -> Option<u64> {
        match self.params.get(name)? {
            Value::Number(number) => number.as_u64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        }
    }

    pub fn float(&self, name: &str) -> Option<f64> {
        match self.params.get(name)? {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        }
    }

    /// The parameter, or the refusal for leaving it out.
    pub fn required(&self, name: &str) -> Result<String, Response> {
        self.text(name)
            .ok_or_else(|| bad_parameter(&format!("{name} is missing")))
    }

    /// Whether results come newest first. `default_desc` is what the
    /// endpoint does without `sort`.
    pub fn descending(&self, default_desc: bool) -> bool {
        match self.text("sort").as_deref() {
            Some("asc") => false,
            Some("desc") => true,
            _ => default_desc,
        }
    }
}

/// Whether a list tells how many items it has in all.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Totals {
    Shown,
    /// The commits API leaves `x-total` and `x-total-pages` out.
    Hidden,
}

/// GitLab stops counting at this many records and leaves the totals out.
const COUNTED_UP_TO: usize = 10_000;

/// One page of `items`, with the offset pagination headers of
/// <https://docs.gitlab.com/api/rest/#offset-based-pagination>.
pub(crate) fn page(base_url: &str, call: &Call, items: Vec<Value>, totals: Totals) -> Response {
    let page = call.number("page").unwrap_or(1).max(1) as usize;
    let per_page = match call.number("per_page") {
        Some(0) | None => 20,
        Some(asked) => asked.min(100) as usize,
    };
    let total = items.len();
    let pages = total.div_ceil(per_page);
    let shown: Vec<Value> = items
        .into_iter()
        .skip((page - 1) * per_page)
        .take(per_page)
        .collect();
    let totals_shown = totals == Totals::Shown && total <= COUNTED_UP_TO;
    let next = (page < pages).then_some(page + 1);
    let previous = (page > 1).then_some(page - 1);

    let link = |to: usize, rel: &str| {
        let mut query: Vec<String> = call
            .query
            .iter()
            .filter(|(name, _)| name != "page" && name != "per_page")
            .map(|(name, value)| format!("{name}={}", encode(value)))
            .collect();
        query.push(format!("page={to}"));
        query.push(format!("per_page={per_page}"));
        format!(
            "<{base_url}{}?{}>; rel=\"{rel}\"",
            call.path,
            query.join("&")
        )
    };
    let mut links = Vec::new();
    if let Some(previous) = previous {
        links.push(link(previous, "prev"));
    }
    if let Some(next) = next {
        links.push(link(next, "next"));
    }
    links.push(link(1, "first"));
    if totals_shown {
        links.push(link(pages.max(1), "last"));
    }

    let number = |value: Option<usize>| value.map(|v| v.to_string()).unwrap_or_default();
    let mut response = json(200, Value::Array(shown));
    set(&mut response, "x-page", &page.to_string());
    set(&mut response, "x-per-page", &per_page.to_string());
    // Not documented: GitLab sends these two empty, not absent, where there
    // is no such page.
    set(&mut response, "x-next-page", &number(next));
    set(&mut response, "x-prev-page", &number(previous));
    if totals_shown {
        set(&mut response, "x-total", &total.to_string());
        set(&mut response, "x-total-pages", &pages.to_string());
    }
    set(&mut response, "link", &links.join(", "));
    response
}

/// Percent-encodes a query value or a path segment.
pub(crate) fn encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}
