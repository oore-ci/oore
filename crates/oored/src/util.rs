use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use axum::Json;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use oore_contract::ApiError;
use sqlx::{QueryBuilder, Sqlite};

/// The longest start of `text` that fits in `max_bytes`.
pub fn truncate_bytes(text: &str, max_bytes: usize) -> &str {
    &text[..text.floor_char_boundary(max_bytes)]
}

/// `text` cut to `max` characters, with an ellipsis when something was cut.
pub fn shortened(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max).collect::<String>() + "…"
}

/// Current UNIX timestamp in seconds.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Resolve the daemon data root directory.
///
/// Resolution order, shared with the `oore` CLI:
/// 1. `OORED_DATA_DIR`
/// 2. `OORE_DATA_DIR`
/// 3. Platform default: `dirs::data_dir()/oore`
pub fn resolve_oored_data_dir() -> anyhow::Result<PathBuf> {
    oore_contract::data_paths::resolve_data_dir(|key| std::env::var(key).ok(), dirs::data_dir())
        .context("could not determine platform data directory (dirs::data_dir)")
}

/// Whether Oore runs in a container, which its image says.
///
/// There a request over loopback proves nothing: a published port reaches the
/// daemon through the web server beside it, whoever sent it.
pub fn in_container() -> bool {
    std::env::var_os("OORE_CONTAINER").is_some_and(|value| value == "1")
}

pub fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// A 429 answer for a stream or rate limit: the error body names the limit
/// and how to recover, and `Retry-After` says when to try again.
pub fn limit_reached_response(
    code: &str,
    message: impl Into<String>,
    retry_after_secs: u64,
) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, retry_after_secs.to_string())],
        Json(ApiError::new(code, message)),
    )
        .into_response()
}

pub type ApiFailure = (StatusCode, Json<ApiError>);

pub type ApiResult<T> = Result<Json<T>, ApiFailure>;

pub fn api_err(status: StatusCode, code: &str, message: impl Into<String>) -> ApiFailure {
    (status, Json(ApiError::new(code, message)))
}

pub fn bad_request(code: &str, message: impl Into<String>) -> ApiFailure {
    api_err(StatusCode::BAD_REQUEST, code, message)
}

pub fn unauthorized(code: &str, message: impl Into<String>) -> ApiFailure {
    api_err(StatusCode::UNAUTHORIZED, code, message)
}

pub fn forbidden(code: &str, message: impl Into<String>) -> ApiFailure {
    api_err(StatusCode::FORBIDDEN, code, message)
}

pub fn not_found(code: &str, message: impl Into<String>) -> ApiFailure {
    api_err(StatusCode::NOT_FOUND, code, message)
}

pub fn conflict(code: &str, message: impl Into<String>) -> ApiFailure {
    api_err(StatusCode::CONFLICT, code, message)
}

pub fn bad_gateway(code: &str, message: impl Into<String>) -> ApiFailure {
    api_err(StatusCode::BAD_GATEWAY, code, message)
}

pub fn internal_err(code: &str, message: impl Into<String>) -> ApiFailure {
    api_err(StatusCode::INTERNAL_SERVER_ERROR, code, message)
}

/// Convenience extension methods for reading optional/boolean/parsed columns from `SqliteRow`.
pub trait SqliteRowExt {
    fn opt<'r, T>(&'r self, col: &str) -> Option<T>
    where
        Option<T>: sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>;

    fn opt_parsed<T: std::str::FromStr>(&self, col: &str) -> Option<T>;

    fn flag(&self, col: &str) -> bool;
}

impl SqliteRowExt for sqlx::sqlite::SqliteRow {
    fn opt<'r, T>(&'r self, col: &str) -> Option<T>
    where
        Option<T>: sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>,
    {
        use sqlx::Row;
        self.try_get::<Option<T>, _>(col).ok().flatten()
    }

    fn opt_parsed<T: std::str::FromStr>(&self, col: &str) -> Option<T> {
        self.opt::<String>(col).and_then(|raw| raw.parse().ok())
    }

    fn flag(&self, col: &str) -> bool {
        use sqlx::Row;
        self.get::<i64, _>(col) != 0
    }
}

/// The SQL direction for a list's `direction` parameter. Newest first by default.
pub fn sort_direction(direction: Option<&str>) -> Result<&'static str, ApiFailure> {
    match direction.unwrap_or("desc") {
        "asc" => Ok("ASC"),
        "desc" => Ok("DESC"),
        _ => Err(bad_request(
            "invalid_input",
            "direction must be asc or desc",
        )),
    }
}

/// Whether a stored build status is final. An unknown one is not.
pub fn is_terminal_build_status(status: &str) -> bool {
    status
        .parse::<oore_contract::BuildStatus>()
        .is_ok_and(|status| status.is_terminal())
}

/// Decodes a standard base64 payload, returning a 400 API failure on invalid input.
pub fn decode_b64(encoded: &str, code: &str, message: &str) -> Result<Vec<u8>, ApiFailure> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| api_err(StatusCode::BAD_REQUEST, code, message))
}

/// Logs a storage error and returns a 500 `store_error` API failure.
pub fn store_error(context: &str, error: impl std::fmt::Display) -> ApiFailure {
    tracing::error!(error = %error, "{context}");
    api_err(StatusCode::INTERNAL_SERVER_ERROR, "store_error", context)
}

/// Logs an error and returns an [`ApiFailure`] with the given status, code, and static message.
pub fn log_api_err<E: std::fmt::Display>(
    status: StatusCode,
    code: &'static str,
    message: &'static str,
) -> impl FnOnce(E) -> ApiFailure {
    move |error| {
        tracing::error!(error = %error, "{message}");
        api_err(status, code, message)
    }
}

pub fn log_bad_request<E: std::fmt::Display>(
    code: &'static str,
    message: &'static str,
) -> impl FnOnce(E) -> ApiFailure {
    log_api_err(StatusCode::BAD_REQUEST, code, message)
}

pub fn log_bad_gateway<E: std::fmt::Display>(
    code: &'static str,
    message: &'static str,
) -> impl FnOnce(E) -> ApiFailure {
    log_api_err(StatusCode::BAD_GATEWAY, code, message)
}

pub fn log_internal_err<E: std::fmt::Display>(
    code: &'static str,
    message: &'static str,
) -> impl FnOnce(E) -> ApiFailure {
    log_api_err(StatusCode::INTERNAL_SERVER_ERROR, code, message)
}

/// A `LIKE` pattern that finds `text` anywhere, with `\` as the escape:
/// follow the bind with `ESCAPE '\'`.
pub fn like_contains(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len() + 2);
    pattern.push('%');
    for character in text.chars() {
        if matches!(character, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern.push('%');
    pattern
}

/// The page and search words a list endpoint was asked for.
pub struct ListPage<'q> {
    limit: i64,
    offset: i64,
    search: Option<&'q str>,
}

impl<'q> ListPage<'q> {
    /// A page of 20, and at most 100, unless the list says otherwise.
    pub fn new(search: Option<&'q str>, limit: Option<i64>, offset: Option<i64>) -> Self {
        Self::sized(search, limit, offset, 20, 100)
    }

    pub fn sized(
        search: Option<&'q str>,
        limit: Option<i64>,
        offset: Option<i64>,
        default: i64,
        max: i64,
    ) -> Self {
        Self {
            limit: limit.unwrap_or(default).clamp(1, max),
            offset: offset.unwrap_or(0).max(0),
            search: search.map(str::trim).filter(|q| !q.is_empty()),
        }
    }

    /// Keeps the rows whose `text` (SQL) has the search words in it. `joined_by`
    /// is `WHERE` or `AND`.
    pub fn push_search(&self, query: &mut QueryBuilder<Sqlite>, joined_by: &str, text: &str) {
        if let Some(search) = self.search {
            query
                .push(format_args!(" {joined_by} lower({text}) LIKE "))
                .push_bind(like_contains(&search.to_lowercase()))
                .push(" ESCAPE '\\'");
        }
    }

    pub fn push_order(&self, query: &mut QueryBuilder<Sqlite>, order: impl std::fmt::Display) {
        query
            .push(format_args!(" ORDER BY {order} LIMIT "))
            .push_bind(self.limit)
            .push(" OFFSET ")
            .push_bind(self.offset);
    }
}

/// `ASC` when a list was asked for `asc`, and `DESC` for anything else.
pub fn asc_or_desc(direction: Option<&str>) -> &'static str {
    if direction == Some("asc") {
        "ASC"
    } else {
        "DESC"
    }
}

/// Closure form of [`store_error`] for `.map_err(map_store_error("..."))`.
pub fn map_store_error<E: std::fmt::Display>(
    message: &'static str,
) -> impl FnOnce(E) -> ApiFailure {
    move |error| store_error(message, error)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Trims an optional string and turns empty/whitespace-only values into `None`.
pub fn trim_opt(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

/// Escapes HTML special characters (`&`, `<`, `>`, `"`, `'`).
pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Collapses control characters/whitespace and truncates to `max` Unicode scalar values.
pub fn clean_text(raw: &str, max: usize) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// Upper-median of an integer slice (used by queue and digest summaries).
pub fn median_upper(values: &mut [i64]) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(values[values.len() / 2])
}

/// Whether a write failed on a UNIQUE constraint, as when a concurrent request
/// inserted the same name between a check and the insert.
pub fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.is_unique_violation())
}

/// Whether a write failed on a FOREIGN KEY constraint, as when a concurrent
/// request removed or attached the referenced row.
pub fn is_foreign_key_violation(error: &sqlx::Error) -> bool {
    // SQLite reports an `ON DELETE RESTRICT` refusal with the trigger
    // constraint code, which sqlx does not classify as a foreign key error.
    matches!(error, sqlx::Error::Database(db)
        if db.is_foreign_key_violation() || db.message().contains("FOREIGN KEY constraint failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_contains_escapes_wildcards() {
        assert_eq!(like_contains(r"a_b%\c"), r"%a\_b\%\\c%");
    }
}
