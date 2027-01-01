//! Apple's error answers, as in
//! <https://developer.apple.com/documentation/appstoreconnectapi/errorresponse>
//! and <https://developer.apple.com/documentation/appstoreconnectapi/interpreting-and-handling-errors>.
//!
//! The documents fix the status, the `code` and the envelope. They give the
//! `title` and `detail` of only a few errors, so most texts here are the ones
//! Apple is seen to send and are marked where they are not documented.
//! Callers are told to match on `code` by prefix, never on the text.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::response::Response;
use serde_json::{Value, json};

use crate::common::json as answer;

static NEXT_ERROR: AtomicU64 = AtomicU64::new(1);

/// A UUID-shaped id that says it comes from a stand-in.
fn error_id() -> String {
    format!(
        "00000000-5741-4e44-8000-{:012x}",
        NEXT_ERROR.fetch_add(1, Ordering::Relaxed)
    )
}

/// One entry of `errors`.
#[derive(Debug, Clone)]
pub struct Problem {
    pub status: u16,
    pub code: String,
    pub title: String,
    pub detail: String,
    pub source: Option<Value>,
    pub meta: Option<Value>,
}

impl Problem {
    pub fn new(status: u16, code: &str, title: &str, detail: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_string(),
            title: title.to_string(),
            detail: detail.into(),
            source: None,
            meta: None,
        }
    }

    /// Names the place in the request entity the error is about.
    pub fn pointer(mut self, pointer: impl Into<String>) -> Self {
        self.source = Some(json!({ "pointer": pointer.into() }));
        self
    }

    /// Names the query parameter the error is about.
    pub fn parameter(mut self, parameter: &str) -> Self {
        self.source = Some(json!({ "parameter": parameter }));
        self
    }

    pub fn meta(mut self, meta: Value) -> Self {
        self.meta = Some(meta);
        self
    }

    pub fn to_json(&self) -> Value {
        let mut error = json!({
            "id": error_id(),
            "status": self.status.to_string(),
            "code": self.code,
            "title": self.title,
            "detail": self.detail,
        });
        if let Some(source) = &self.source {
            error["source"] = source.clone();
        }
        if let Some(meta) = &self.meta {
            error["meta"] = meta.clone();
        }
        error
    }

    pub fn response(&self) -> Response {
        answer(self.status, json!({ "errors": [self.to_json()] }))
    }
}

impl From<Problem> for Response {
    fn from(problem: Problem) -> Self {
        problem.response()
    }
}

pub type Outcome<T> = Result<T, Problem>;

/// The 401 for a missing, malformed, badly signed or expired token, with the
/// title and detail Apple is seen to send.
pub fn not_authorized() -> Problem {
    Problem::new(
        401,
        "NOT_AUTHORIZED",
        "Authentication credentials are missing or invalid.",
        "Provide a properly configured and signed bearer token, and make sure that it has not expired. Learn more about Generating Tokens for API Requests https://developer.apple.com/go/?id=api-generating-tokens",
    )
}

/// 403: "the method and path combination is valid, but not allowed due to
/// business rules; for example, because the caller's role permissions don't
/// allow access".
pub fn forbidden() -> Problem {
    Problem::new(
        403,
        "FORBIDDEN_ERROR",
        "This request is forbidden for security reasons",
        "The API key in use does not allow this request",
    )
}

/// 404 for an id that names nothing.
pub fn not_found(kind: &str, id: &str) -> Problem {
    Problem::new(
        404,
        "NOT_FOUND",
        "The specified resource does not exist",
        format!("There is no resource of type '{kind}' with id '{id}'"),
    )
}

/// 404 for a path that is not in the API.
pub fn path_error(path: &str) -> Problem {
    Problem::new(
        404,
        "PATH_ERROR",
        "The specified path does not exist",
        format!("The path provided does not match a defined resource type. ({path})"),
    )
}

pub fn method_not_allowed() -> Problem {
    Problem::new(
        405,
        "METHOD_NOT_ALLOWED",
        "The request method is not valid for the resource path.",
        "The request method used for this request is not valid for the resource path. Please consult the documentation.",
    )
}

/// A real App Store Connect path this stand-in has no handler for. Apple
/// never sends this; it is here so a test sees the gap instead of a 404 that
/// looks like Apple's.
pub fn not_covered(what: &str) -> Problem {
    Problem::new(
        501,
        "STAND_IN.NOT_COVERED",
        "The Apple stand-in does not serve this",
        format!("{what} exists at Apple, and the stand-in has no handler for it"),
    )
}

/// 400 `PARAMETER_ERROR.ILLEGAL`: "the parameter is not valid in this API".
pub fn parameter_illegal(name: &str) -> Problem {
    Problem::new(
        400,
        "PARAMETER_ERROR.ILLEGAL",
        "A parameter is not allowed for this request",
        format!("The parameter '{name}' can not be used with this request"),
    )
    .parameter(name)
}

/// 400 `PARAMETER_ERROR.INVALID`: "the parameter is allowed but has an
/// invalid value or type". The title is the one in Apple's example.
pub fn parameter_invalid(name: &str, detail: impl Into<String>) -> Problem {
    Problem::new(
        400,
        "PARAMETER_ERROR.INVALID",
        "A parameter has an invalid value",
        detail,
    )
    .parameter(name)
}

pub fn parameter_required(name: &str) -> Problem {
    Problem::new(
        400,
        "PARAMETER_ERROR.REQUIRED",
        "A required parameter is missing",
        format!("You must provide a value for the parameter '{name}' with this request"),
    )
    .parameter(name)
}

/// 400: the request entity "is not valid JSON".
pub fn entity_invalid(detail: impl Into<String>) -> Problem {
    Problem::new(
        400,
        "ENTITY_INVALID",
        "The request entity is not valid JSON",
        detail,
    )
}

/// 422: the entity "is JSON but it is not the right format; for example, it
/// contains misspelled keys for data or attributes".
pub fn unprocessable(detail: impl Into<String>) -> Problem {
    Problem::new(
        422,
        "ENTITY_UNPROCESSABLE",
        "The request entity is not a valid request entity",
        detail,
    )
}

/// 409 `ENTITY_ERROR…`: "the request entity is valid and in the right
/// format, but the data in it is unacceptable".
pub fn entity(code: &str, title: &str, detail: impl Into<String>) -> Problem {
    Problem::new(409, code, title, detail)
}

pub fn attribute_invalid(name: &str, detail: impl Into<String>) -> Problem {
    entity(
        "ENTITY_ERROR.ATTRIBUTE.INVALID",
        "An attribute value is invalid.",
        detail,
    )
    .pointer(format!("/data/attributes/{name}"))
}

/// A value another resource already has, such as Apple's own example of "a
/// duplicate locale".
pub fn attribute_duplicate(name: &str, detail: impl Into<String>) -> Problem {
    entity(
        "ENTITY_ERROR.ATTRIBUTE.INVALID.DUPLICATE",
        "The provided entity includes an attribute with a value that has already been used",
        detail,
    )
    .pointer(format!("/data/attributes/{name}"))
}

pub fn attribute_required(name: &str) -> Problem {
    entity(
        "ENTITY_ERROR.ATTRIBUTE.REQUIRED",
        "The provided entity is missing a required attribute",
        format!("You must provide a value for the attribute '{name}' with this request"),
    )
    .pointer(format!("/data/attributes/{name}"))
}

pub fn relationship_invalid(name: &str, detail: impl Into<String>) -> Problem {
    entity(
        "ENTITY_ERROR.RELATIONSHIP.INVALID",
        "The provided entity includes a relationship with an invalid value",
        detail,
    )
    .pointer(format!("/data/relationships/{name}"))
}

pub fn relationship_required(name: &str) -> Problem {
    entity(
        "ENTITY_ERROR.RELATIONSHIP.REQUIRED",
        "The provided entity is missing a required relationship",
        format!("You must provide a value for the relationship '{name}' with this request"),
    )
    .pointer(format!("/data/relationships/{name}"))
}

/// 409 `STATE_ERROR`: the request is well formed, and the state of a
/// resource does not allow it.
pub fn state(detail: impl Into<String>) -> Problem {
    Problem::new(
        409,
        "STATE_ERROR",
        "The request cannot be fulfilled because of the state of another resource.",
        detail,
    )
}

/// An attribute the resource's state no longer lets the caller change.
pub fn attribute_locked(name: &str) -> Problem {
    Problem::new(
        409,
        "STATE_ERROR",
        "An attribute value is not acceptable for the current resource state.",
        format!("The attribute '{name}' can not be modified."),
    )
    .pointer(format!("/data/attributes/{name}"))
}

/// 429, as in
/// <https://developer.apple.com/documentation/appstoreconnectapi/identifying-rate-limits>.
pub fn rate_limited() -> Problem {
    Problem::new(
        429,
        "RATE_LIMIT_EXCEEDED",
        "The request rate limit has been reached.",
        "We've received too many requests for this API. Please wait and try again or slow down your request rate.",
    )
}
