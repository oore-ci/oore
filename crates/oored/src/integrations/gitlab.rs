use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use anyhow::Context;
use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use base64::Engine;
use chrono::NaiveDate;
use oore_contract::{
    GitLabAuthorizeRequest, GitLabAuthorizeResponse, GitLabCompleteResponse,
    GitLabCredentialStatusResponse, GitLabRepositoryWebhookSecretResponse, GitLabStartRequest,
    Integration, IntegrationAuthMode, IntegrationInstallation, ReplaceGitLabTokenRequest,
};
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Row, Sqlite};
use tracing::{error, info, warn};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{
    callback_state_hash, current_integration_writer, error_page, open_token, require_remote_mode,
    row_to_installation, seal_token, validate_redirect_origin,
};
use crate::AppState;
use crate::crypto;
use crate::extractors::AuthUser;
use crate::incidents::{self, IncidentInput};
use crate::rbac::check_permission;
use crate::runners::RunnerAuth;
use crate::token::generate_token;
use crate::util::{
    ApiFailure, ApiResult, bad_gateway, bad_request, conflict, forbidden, internal_err,
    log_bad_gateway, log_internal_err, map_store_error, not_found, now_unix,
};

enum GitLabCredentials {
    OauthApp {
        client_id: String,
        client_secret: Zeroizing<String>,
    },
    PersonalToken {
        access_token: Zeroizing<String>,
    },
}

fn required_gitlab_value(value: Option<String>, field: &'static str) -> Result<String, ApiFailure> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            bad_request(
                "invalid_input",
                format!("{field} is required for this authentication mode"),
            )
        })
}

/// Maximum age (seconds) for a GitLab OAuth state token.
const STATE_MAX_AGE_SECS: i64 = 600; // 10 minutes
const MAX_AVATAR_BYTES: usize = 2 * 1024 * 1024;
const GITLAB_TOKEN_EXPIRY_WARNING_SECS: i64 = 30 * 24 * 60 * 60;
const GITLAB_HEALTH_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

#[derive(Clone)]
struct PendingGitLabState {
    integration_id: String,
    user_id: String,
    expires_at: i64,
}

// OAuth state remains process-local and fails closed after a daemon restart.
static PENDING_OAUTH_STATES: OnceLock<tokio::sync::Mutex<HashMap<String, PendingGitLabState>>> =
    OnceLock::new();
static OAUTH_REFRESH_LOCKS: OnceLock<
    tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
> = OnceLock::new();

fn pending_oauth_states() -> &'static tokio::sync::Mutex<HashMap<String, PendingGitLabState>> {
    PENDING_OAUTH_STATES.get_or_init(Default::default)
}

async fn oauth_refresh_lock(integration_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    OAUTH_REFRESH_LOCKS
        .get_or_init(Default::default)
        .lock()
        .await
        .entry(integration_id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

async fn register_pending_oauth_state(token: &str, integration_id: &str, user_id: &str) {
    let now = now_unix();
    let mut pending = pending_oauth_states().lock().await;
    pending.retain(|_, state| state.expires_at >= now && state.integration_id != integration_id);
    pending.insert(
        callback_state_hash(token),
        PendingGitLabState {
            integration_id: integration_id.to_string(),
            user_id: user_id.to_string(),
            expires_at: now + STATE_MAX_AGE_SECS,
        },
    );
}

async fn consume_pending_oauth_state(token: &str) -> Option<PendingGitLabState> {
    let now = now_unix();
    let mut pending = pending_oauth_states().lock().await;
    pending.retain(|_, state| state.expires_at >= now);
    pending.remove(&callback_state_hash(token))
}

fn avatar_content_type(declared: Option<&str>, body: &[u8]) -> Option<&'static str> {
    match declared.map(str::trim) {
        Some("image/png") => Some("image/png"),
        Some("image/jpeg" | "image/jpg") => Some("image/jpeg"),
        Some("image/gif") => Some("image/gif"),
        Some("image/webp") => Some("image/webp"),
        Some("image/avif") => Some("image/avif"),
        Some("image/svg+xml") => Some("image/svg+xml"),
        Some("application/octet-stream" | "binary/octet-stream") | None => {
            sniff_avatar_content_type(body)
        }
        _ => None,
    }
}

fn sniff_avatar_content_type(body: &[u8]) -> Option<&'static str> {
    if body.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if body.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if body.starts_with(b"GIF87a") || body.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if body.len() >= 12 && body.starts_with(b"RIFF") && &body[8..12] == b"WEBP" {
        Some("image/webp")
    } else if body.len() >= 12
        && &body[4..8] == b"ftyp"
        && matches!(&body[8..12], b"avif" | b"avis")
    {
        Some("image/avif")
    } else {
        None
    }
}

fn gitlab_http_client() -> Result<&'static reqwest::Client, ApiFailure> {
    super::scm_http_client().map_err(log_internal_err(
        "http_client_error",
        "Failed to create GitLab client",
    ))
}

pub(crate) fn with_gitlab_auth(
    request: reqwest::RequestBuilder,
    auth_mode: &str,
    token: &str,
) -> reqwest::RequestBuilder {
    let request = request.header("User-Agent", "oore-ci");
    if auth_mode == "oauth_app" {
        request.header("Authorization", format!("Bearer {token}"))
    } else {
        request.header("PRIVATE-TOKEN", token)
    }
}

#[derive(Deserialize)]
struct GitLabUser {
    id: i64,
    username: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct GitLabPersonalTokenMetadata {
    active: bool,
    revoked: bool,
    expires_at: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
}

impl GitLabPersonalTokenMetadata {
    /// Whether the token's scopes let Oore list projects and check code out.
    fn reads_projects_and_code(&self) -> bool {
        let has = |scope: &str| self.scopes.iter().any(|s| s == "api" || s == scope);
        has("read_api") && has("read_repository")
    }
}

#[derive(Deserialize)]
struct GitLabTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

#[derive(Debug)]
enum GitLabPersonalTokenProbeError {
    Rejected,
    Unavailable,
}

fn personal_token_expiry(value: Option<&str>) -> Option<i64> {
    value
        .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|date| date.and_utc().timestamp())
}

async fn record_credential_health(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    auth_mode: &str,
    status: &str,
) -> anyhow::Result<()> {
    let deduplication_key = format!("source-credential:{integration_id}");
    if status == "unknown" {
        return Ok(());
    }
    let now = now_unix();
    if status == "valid" {
        incidents::resolve_incident(pool, &deduplication_key).await?;
        sqlx::query(
            "UPDATE integrations SET status = 'active', status_reason = NULL, \
             status_checked_at = ?1, updated_at = ?1 WHERE id = ?2",
        )
        .bind(now)
        .bind(integration_id)
        .execute(pool)
        .await?;
        return Ok(());
    }
    let source_name: String = sqlx::query_scalar(
        "SELECT COALESCE(display_name, 'GitLab source') FROM integrations WHERE id = ?1",
    )
    .bind(integration_id)
    .fetch_one(pool)
    .await?;
    let repair_action = if auth_mode == "oauth_app" {
        "Reconnect GitLab"
    } else {
        "Replace access token"
    };
    let severity = if status == "expiring" {
        "warning"
    } else {
        "critical"
    };
    let repair_url = format!("/settings/integrations/{integration_id}?tab=connection");
    incidents::open_incident(
        pool,
        IncidentInput {
            deduplication_key: &deduplication_key,
            severity,
            reason: status,
            resource_kind: "source",
            resource_id: integration_id,
            resource_name: &source_name,
            repair_action,
            repair_url: &repair_url,
            audience_resource: "integrations",
            audience_action: "write",
        },
    )
    .await?;
    if matches!(status, "expired" | "rejected" | "refresh_failed") {
        sqlx::query(
            "UPDATE integrations SET status = 'error', status_reason = ?1, \
             status_checked_at = ?2, updated_at = ?2 WHERE id = ?3",
        )
        .bind(status)
        .bind(now)
        .bind(integration_id)
        .execute(pool)
        .await?;
    } else {
        sqlx::query("UPDATE integrations SET status_checked_at = ?1 WHERE id = ?2")
            .bind(now)
            .bind(integration_id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

fn personal_token_status(
    metadata: &GitLabPersonalTokenMetadata,
    expires_at: Option<i64>,
    now: i64,
) -> &'static str {
    if metadata.revoked || !metadata.active {
        "rejected"
    } else if expires_at.is_some_and(|expiry| expiry <= now) {
        "expired"
    } else if expires_at.is_some_and(|expiry| expiry - now <= GITLAB_TOKEN_EXPIRY_WARNING_SECS) {
        "expiring"
    } else {
        "valid"
    }
}

fn authenticated_rejection_reason(expires_at: Option<i64>, now: i64) -> &'static str {
    if expires_at.is_some_and(|expiry| expiry <= now) {
        "expired"
    } else {
        "rejected"
    }
}

async fn expiry_warning_is_open(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM operator_incidents \
         WHERE deduplication_key = ?1 AND status = 'open' AND reason = 'expiring')",
    )
    .bind(format!("source-credential:{integration_id}"))
    .fetch_one(pool)
    .await
}

/// The credential a request to GitLab was sent with, for looking again when
/// GitLab answers it with 401.
#[derive(Clone, Copy)]
pub(crate) struct Sent<'a> {
    pub encryption_key: &'a [u8],
    pub token: &'a str,
}

/// Whether GitLab refuses the token itself. A 401 can come from one endpoint
/// or from something in front of GitLab, so GitLab says to ask `GET /user`
/// with the same token
/// (<https://docs.gitlab.com/api/rest/troubleshooting/#status-code-401>).
/// Only a 401 there too counts.
async fn gitlab_refuses_token(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    auth_mode: &str,
    token: &str,
) -> anyhow::Result<bool> {
    let host_url: String = sqlx::query_scalar("SELECT host_url FROM integrations WHERE id = ?1")
        .bind(integration_id)
        .fetch_one(pool)
        .await?;
    let Ok(origin) = normalize_gitlab_host_url(&host_url) else {
        return Ok(false);
    };
    let client = super::scm_http_client().map_err(anyhow::Error::msg)?;
    let request = with_gitlab_auth(
        client.get(format!("{origin}/api/v4/user")),
        auth_mode,
        token,
    );
    Ok(match request.send().await {
        Ok(response) => response.status() == reqwest::StatusCode::UNAUTHORIZED,
        Err(error) => {
            warn!(%error, integration_id, "could not confirm a 401 from GitLab");
            false
        }
    })
}

async fn classify_authenticated_gitlab_response(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    auth_mode: &str,
    sent: Sent<'_>,
    status: reqwest::StatusCode,
) -> anyhow::Result<Option<&'static str>> {
    if status.is_success() {
        // A token about to expire still works, so only the daily check clears
        // that warning.
        if !expiry_warning_is_open(pool, integration_id).await? {
            record_credential_health(pool, integration_id, auth_mode, "valid").await?;
        }
        return Ok(None);
    }
    // A 403 is about one project or scope; the credential itself is fine.
    if status != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(None);
    }
    if !gitlab_refuses_token(pool, integration_id, auth_mode, sent.token).await? {
        warn!(
            integration_id,
            "GitLab answered 401 to one request and still takes the credential"
        );
        return Ok(None);
    }
    if auth_mode == "oauth_app" {
        // Oore renews by its own clock, and GitLab may have ended the access
        // token sooner. One renewal, unless another request made it already.
        match renew_oauth_access_token(pool, sent.encryption_key, integration_id, Some(sent.token))
            .await
        {
            Ok(()) => return Ok(None),
            Err(error) if refresh_may_work_later(&error) => {
                warn!(%error, integration_id, "GitLab OAuth credential not refreshed; will retry");
                return Ok(None);
            }
            Err(error) => {
                error!(%error, integration_id, "failed to refresh GitLab OAuth credential");
            }
        }
    }
    let saved: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT encrypted_value, expires_at FROM integration_credentials \
         WHERE integration_id = ?1 AND credential_type = 'access_token'",
    )
    .bind(integration_id)
    .fetch_optional(pool)
    .await?;
    // A late 401 for a token that has been replaced says nothing about the new
    // one.
    if let Some((encrypted, _)) = &saved
        && crypto::decrypt(encrypted, sent.encryption_key)
            .is_ok_and(|current| current != sent.token)
    {
        return Ok(None);
    }
    let expires_at = saved.and_then(|(_, expires_at)| expires_at);
    let reason = authenticated_rejection_reason(expires_at, now_unix());
    record_credential_health(pool, integration_id, auth_mode, reason).await?;
    Ok(Some(reason))
}

async fn send_and_classify(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    auth_mode: &str,
    sent: Sent<'_>,
    request: reqwest::RequestBuilder,
    on_err: impl FnOnce(reqwest::Error) -> ApiFailure,
) -> Result<reqwest::Response, ApiFailure> {
    let again = request.try_clone();
    let response = request.send().await.map_err(on_err)?;
    let refused = classify_authenticated_gitlab_response(
        pool,
        integration_id,
        auth_mode,
        sent,
        response.status(),
    )
    .await
    .map_err(map_store_error("Failed to store source health"))?;
    if response.status() != reqwest::StatusCode::UNAUTHORIZED
        || refused.is_some()
        || auth_mode != "oauth_app"
    {
        return Ok(response);
    }
    // GitLab ended the token early and it was renewed: the request goes once
    // more with the new one. GitLab did nothing for the first.
    let Some(again) = again else {
        return Ok(response);
    };
    let token = access_token(pool, sent.encryption_key, integration_id).await?;
    if token == sent.token {
        return Ok(response);
    }
    let (client, Ok(mut request)) = again.build_split() else {
        return Ok(response);
    };
    let Ok(header) = format!("Bearer {token}").parse() else {
        return Ok(response);
    };
    request.headers_mut().insert("Authorization", header);
    let response = match client.execute(request).await {
        Ok(response) => response,
        Err(error) => {
            warn!(%error, integration_id, "GitLab did not answer a request sent again");
            return Ok(response);
        }
    };
    let sent = Sent {
        token: &token,
        ..sent
    };
    classify_authenticated_gitlab_response(
        pool,
        integration_id,
        auth_mode,
        sent,
        response.status(),
    )
    .await
    .map_err(map_store_error("Failed to store source health"))?;
    Ok(response)
}

async fn probe_gitlab_get<T: serde::de::DeserializeOwned>(
    host_url: &str,
    token: &str,
    path: &str,
) -> Result<T, GitLabPersonalTokenProbeError> {
    let client =
        super::scm_http_client().map_err(|_| GitLabPersonalTokenProbeError::Unavailable)?;
    let origin = normalize_gitlab_host_url(host_url)
        .map_err(|_| GitLabPersonalTokenProbeError::Unavailable)?;
    let response = client
        .get(format!("{origin}/api/v4/{path}"))
        .header("PRIVATE-TOKEN", token)
        .header("User-Agent", "oore-ci")
        .send()
        .await
        .map_err(|_| GitLabPersonalTokenProbeError::Unavailable)?;

    if matches!(
        response.status(),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        return Err(GitLabPersonalTokenProbeError::Rejected);
    }
    if !response.status().is_success() {
        return Err(GitLabPersonalTokenProbeError::Unavailable);
    }
    response
        .json()
        .await
        .map_err(|_| GitLabPersonalTokenProbeError::Unavailable)
}

async fn probe_personal_token(
    host_url: &str,
    token: &str,
) -> Result<GitLabPersonalTokenMetadata, GitLabPersonalTokenProbeError> {
    probe_gitlab_get(host_url, token, "personal_access_tokens/self").await
}

async fn personal_token_username(
    host_url: &str,
    token: &str,
) -> Result<String, GitLabPersonalTokenProbeError> {
    probe_gitlab_get::<GitLabUser>(host_url, token, "user")
        .await
        .map(|user| user.username)
}

async fn probe_and_update_personal_token(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    host_url: &str,
    token: &str,
    known_expiry: Option<i64>,
    now: i64,
    // The encrypted token a health check read, whose result must not land on
    // a token saved since.
    tested: Option<&str>,
) -> anyhow::Result<(&'static str, Option<i64>)> {
    let (status, expires_at, should_update) = match probe_personal_token(host_url, token).await {
        Ok(metadata) => {
            let expires_at = personal_token_expiry(metadata.expires_at.as_deref());
            (
                personal_token_status(&metadata, expires_at, now),
                expires_at,
                true,
            )
        }
        Err(GitLabPersonalTokenProbeError::Rejected) => (
            authenticated_rejection_reason(known_expiry, now),
            known_expiry,
            tested.is_some(),
        ),
        Err(GitLabPersonalTokenProbeError::Unavailable) => {
            ("unknown", known_expiry, tested.is_some())
        }
    };
    if should_update {
        let updated = sqlx::query(
            "UPDATE integration_credentials SET expires_at = ?1, updated_at = ?2 \
             WHERE integration_id = ?3 AND credential_type = 'access_token' \
               AND (?4 IS NULL OR encrypted_value = ?4)",
        )
        .bind(expires_at)
        .bind(now)
        .bind(integration_id)
        .bind(tested)
        .execute(pool)
        .await?;
        if tested.is_some() && updated.rows_affected() == 0 {
            return Ok((status, expires_at));
        }
    }
    record_credential_health(pool, integration_id, "personal_token", status).await?;
    Ok((status, expires_at))
}

async fn load_decrypted_credentials(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    types: &[&str],
) -> anyhow::Result<HashMap<String, String>> {
    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT credential_type, encrypted_value FROM integration_credentials WHERE integration_id = ",
    );
    query.push_bind(integration_id);
    query.push(" AND credential_type IN (");
    let mut sep = query.separated(", ");
    for ty in types {
        sep.push_bind(*ty);
    }
    sep.push_unseparated(")");
    let rows = query.build().fetch_all(pool).await?;
    let mut values = HashMap::with_capacity(rows.len());
    for row in rows {
        values.insert(
            row.get::<String, _>("credential_type"),
            crypto::decrypt(&row.get::<String, _>("encrypted_value"), encryption_key)?,
        );
    }
    Ok(values)
}

async fn upsert_credential<'e, E: sqlx::Executor<'e, Database = Sqlite>>(
    executor: E,
    integration_id: &str,
    credential_type: &str,
    encrypted_value: &str,
    expires_at: Option<i64>,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO integration_credentials (id, integration_id, credential_type, encrypted_value, expires_at, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6) \
         ON CONFLICT(integration_id, credential_type) DO UPDATE SET \
         encrypted_value = excluded.encrypted_value, expires_at = excluded.expires_at, updated_at = excluded.updated_at",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(integration_id)
    .bind(credential_type)
    .bind(encrypted_value)
    .bind(expires_at)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(())
}

async fn post_oauth_token(
    client: &reqwest::Client,
    host_url: &str,
    form: &[(&str, &str)],
) -> anyhow::Result<GitLabTokenResponse> {
    let response = client
        .post(format!("{host_url}/oauth/token"))
        .form(form)
        .header("User-Agent", "oore-ci")
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

/// Whether a token refresh failed without GitLab refusing it: GitLab was
/// unreachable or busy, or our database was. The saved token may still work.
fn refresh_may_work_later(error: &anyhow::Error) -> bool {
    if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        return !matches!(
            error.status(),
            Some(reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNAUTHORIZED)
        );
    }
    error.downcast_ref::<sqlx::Error>().is_some()
}

pub(crate) fn start_credential_health_monitor(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            if let Err(error) = check_credentials_once(&state).await {
                warn!(%error, "GitLab credential health check failed");
            }
            tokio::time::sleep(std::time::Duration::from_secs(
                GITLAB_HEALTH_CHECK_INTERVAL_SECS.saturating_sub(60),
            ))
            .await;
        }
    });
}

async fn check_credentials_once(state: &AppState) -> anyhow::Result<()> {
    let rows = sqlx::query(
        "SELECT i.id, i.host_url, c.encrypted_value, c.expires_at \
         FROM integrations i JOIN integration_credentials c ON c.integration_id = i.id \
         WHERE i.provider = 'gitlab' AND i.auth_mode = 'personal_token' \
         AND c.credential_type = 'access_token' AND i.status IN ('active', 'error')",
    )
    .fetch_all(&state.db)
    .await?;
    for row in rows {
        let integration_id: String = row.get("id");
        let host_url: String = row.get("host_url");
        let encrypted: String = row.get("encrypted_value");
        let known_expiry: Option<i64> = row.get("expires_at");
        let token = match crypto::decrypt(&encrypted, &state.encryption_key) {
            Ok(token) => token,
            Err(error) => {
                warn!(%error, %integration_id, "failed to decrypt GitLab credential for health check");
                continue;
            }
        };
        probe_and_update_personal_token(
            &state.db,
            &integration_id,
            &host_url,
            &token,
            known_expiry,
            now_unix(),
            Some(&encrypted),
        )
        .await?;
    }
    let oauth_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM integrations WHERE provider = 'gitlab' AND auth_mode = 'oauth_app' \
         AND status IN ('active', 'error')",
    )
    .fetch_all(&state.db)
    .await?;
    for integration_id in oauth_ids {
        if let Err((_, error)) =
            access_token(&state.db, &state.encryption_key, &integration_id).await
        {
            warn!(%integration_id, code = %error.code, "GitLab OAuth health check requires repair");
        }
    }
    Ok(())
}

pub(crate) async fn access_token(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
) -> Result<String, ApiFailure> {
    let row = sqlx::query(
        "SELECT i.auth_mode, c.encrypted_value, c.expires_at \
         FROM integrations i LEFT JOIN integration_credentials c \
           ON c.integration_id = i.id AND c.credential_type = 'access_token' \
         WHERE i.id = ?1 AND i.provider = 'gitlab'",
    )
    .bind(integration_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to fetch source credentials"))?
    .ok_or_else(|| not_found("not_found", "GitLab source not found"))?;
    let auth_mode: String = row.get("auth_mode");
    let expires_at: Option<i64> = row.get("expires_at");
    if auth_mode == "oauth_app"
        && expires_at.is_none_or(|expiry| expiry <= now_unix() + 60)
        && let Err(error) =
            renew_oauth_access_token(pool, encryption_key, integration_id, None).await
    {
        if refresh_may_work_later(&error) {
            warn!(%error, integration_id, "GitLab OAuth credential not refreshed; will retry");
            return Err(bad_gateway(
                "source_api_error",
                "GitLab could not renew its authorization right now. Try again soon.",
            ));
        }
        error!(%error, integration_id, "failed to refresh GitLab OAuth credential");
        if let Err(record_error) =
            record_credential_health(pool, integration_id, "oauth_app", "refresh_failed").await
        {
            error!(%record_error, integration_id, "failed to record GitLab OAuth refresh incident");
        }
        return Err(conflict(
            "gitlab_reconnect_required",
            format!(
                "GitLab authorization needs repair. Reconnect the source at /settings/integrations/{integration_id}?tab=connection"
            ),
        ));
    }
    let encrypted: Option<String> = sqlx::query_scalar(
        "SELECT encrypted_value FROM integration_credentials \
         WHERE integration_id = ?1 AND credential_type = 'access_token'",
    )
    .bind(integration_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to fetch source credentials"))?;
    let encrypted = encrypted.ok_or_else(|| {
        conflict(
            "missing_credentials",
            "GitLab access token is missing; reconnect or re-authorize the source",
        )
    })?;
    crypto::decrypt(&encrypted, encryption_key).map_err(log_internal_err(
        "encryption_error",
        "Failed to decrypt source credentials",
    ))
}

/// Refreshes to the end even if the caller goes away, such as a request whose
/// browser left: GitLab has then replaced the refresh token, and the new pair
/// must be stored.
///
/// With `refused`, the access token GitLab answered 401, the token is renewed
/// whatever its expiry says, unless it has been replaced since.
async fn renew_oauth_access_token(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    refused: Option<&str>,
) -> anyhow::Result<()> {
    let pool = pool.clone();
    let encryption_key = Zeroizing::new(encryption_key.to_vec());
    let integration_id = integration_id.to_string();
    let refused = refused.map(|token| Zeroizing::new(token.to_string()));
    tokio::spawn(async move {
        let refused = refused.as_ref().map(|token| token.as_str());
        refresh_oauth_access_token(&pool, &encryption_key, &integration_id, refused).await
    })
    .await
    .context("GitLab OAuth refresh stopped")?
}

async fn refresh_oauth_access_token(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    refused: Option<&str>,
) -> anyhow::Result<()> {
    let lock = oauth_refresh_lock(integration_id).await;
    let _guard = lock.lock().await;
    let row = sqlx::query(
        "SELECT i.host_url, c.expires_at, c.encrypted_value FROM integrations i \
         JOIN integration_credentials c ON c.integration_id = i.id \
         WHERE i.id = ?1 AND i.auth_mode = 'oauth_app' AND c.credential_type = 'access_token'",
    )
    .bind(integration_id)
    .fetch_one(pool)
    .await?;
    if let Some(refused) = refused {
        // A refresh token works once. If the saved access token is no longer
        // the refused one, another request has renewed the pair.
        let saved = crypto::decrypt(&row.get::<String, _>("encrypted_value"), encryption_key)?;
        if saved != refused {
            return Ok(());
        }
    } else {
        let expires_at: Option<i64> = row.get("expires_at");
        if expires_at.is_some_and(|expiry| expiry > now_unix() + 60) {
            return Ok(());
        }
    }
    let host_url = normalize_gitlab_host_url(&row.get::<String, _>("host_url"))
        .map_err(|_| anyhow::anyhow!("GitLab host is invalid"))?;
    let values = load_decrypted_credentials(
        pool,
        encryption_key,
        integration_id,
        &["refresh_token", "oauth_client_id", "oauth_client_secret"],
    )
    .await?;
    let refresh_token = values
        .get("refresh_token")
        .context("GitLab OAuth refresh token is missing")?;
    let client_id = values
        .get("oauth_client_id")
        .context("GitLab OAuth client ID is missing")?;
    let client_secret = values
        .get("oauth_client_secret")
        .context("GitLab OAuth client secret is missing")?;
    let client = super::scm_http_client().map_err(anyhow::Error::msg)?;
    let tokens = post_oauth_token(
        client,
        &host_url,
        &[
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("refresh_token", refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ],
    )
    .await?;
    let replacement_refresh = tokens
        .refresh_token
        .as_deref()
        .context("GitLab OAuth refresh omitted the replacement refresh token")?;
    let encrypted_access = crypto::encrypt(&tokens.access_token, encryption_key)?;
    let encrypted_refresh = crypto::encrypt(replacement_refresh, encryption_key)?;
    let now = now_unix();
    let expires_at = tokens.expires_in.map(|seconds| now + seconds);
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let access = sqlx::query(
        "UPDATE integration_credentials SET encrypted_value = ?1, expires_at = ?2, updated_at = ?3 \
         WHERE integration_id = ?4 AND credential_type = 'access_token'",
    )
    .bind(encrypted_access)
    .bind(expires_at)
    .bind(now)
    .bind(integration_id)
    .execute(&mut *tx)
    .await?;
    let refresh = sqlx::query(
        "UPDATE integration_credentials SET encrypted_value = ?1, updated_at = ?2 \
         WHERE integration_id = ?3 AND credential_type = 'refresh_token'",
    )
    .bind(encrypted_refresh)
    .bind(now)
    .bind(integration_id)
    .execute(&mut *tx)
    .await?;
    anyhow::ensure!(
        access.rows_affected() == 1 && refresh.rows_affected() == 1,
        "GitLab OAuth token pair is incomplete"
    );
    tx.commit().await?;
    record_credential_health(pool, integration_id, "oauth_app", "valid").await?;
    Ok(())
}

pub(crate) async fn fetch_repository_avatar(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    host_url: &str,
    auth_mode: &str,
    repository_external_id: &str,
    avatar_url: &str,
) -> Result<(String, Vec<u8>), ApiFailure> {
    let host_origin = normalize_gitlab_host_url(host_url)?;
    // GitLab may give a namespace's avatar as a path on its own host.
    let parsed_avatar_url = url::Url::parse(&host_origin)
        .and_then(|host| host.join(avatar_url))
        .map_err(|_| {
            bad_gateway(
                "gitlab_avatar_invalid",
                "GitLab returned an invalid repository avatar URL",
            )
        })?;
    if !matches!(parsed_avatar_url.scheme(), "http" | "https")
        || parsed_avatar_url.host_str().is_none()
        || !parsed_avatar_url.username().is_empty()
        || parsed_avatar_url.password().is_some()
        || parsed_avatar_url.origin().ascii_serialization() != host_origin
    {
        return Err(bad_gateway(
            "gitlab_avatar_invalid",
            "GitLab returned an untrusted repository avatar URL",
        ));
    }

    let path_segments = parsed_avatar_url
        .path_segments()
        .map_or_default(Iterator::collect::<Vec<_>>);
    let group_id = path_segments
        .windows(3)
        .find(|s| s[0] == "group" && s[1] == "avatar")
        .map(|s| s[2])
        .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()));
    let avatar_api_url = if let Some(group_id) = group_id {
        format!("{host_origin}/api/v4/groups/{group_id}/avatar")
    } else {
        format!(
            "{host_origin}/api/v4/projects/{}/avatar",
            urlencoding::encode(repository_external_id)
        )
    };

    let token = access_token(pool, encryption_key, integration_id).await?;
    let request = with_gitlab_auth(
        gitlab_http_client()?
            .get(avatar_api_url)
            .header("Accept", "image/*"),
        auth_mode,
        &token,
    );
    let mut response = send_and_classify(
        pool,
        integration_id,
        auth_mode,
        Sent {
            encryption_key,
            token: &token,
        },
        request,
        log_bad_gateway(
            "gitlab_avatar_unavailable",
            "Failed to fetch the GitLab repository avatar",
        ),
    )
    .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        // The project or group has no avatar (any more).
        return Err(not_found("not_found", "GitLab repository avatar not found"));
    }
    if !response.status().is_success() {
        error!(status = %response.status(), "GitLab repository avatar request failed");
        return Err(bad_gateway(
            "gitlab_avatar_unavailable",
            "Failed to fetch the GitLab repository avatar",
        ));
    }
    if response
        .content_length()
        .is_some_and(|size| size > MAX_AVATAR_BYTES as u64)
    {
        return Err(bad_gateway(
            "gitlab_avatar_too_large",
            "GitLab repository avatar exceeds the size limit",
        ));
    }

    let declared_content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_string());

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(log_bad_gateway(
        "gitlab_avatar_unavailable",
        "Failed to fetch the GitLab repository avatar",
    ))? {
        if body.len() + chunk.len() > MAX_AVATAR_BYTES {
            return Err(bad_gateway(
                "gitlab_avatar_too_large",
                "GitLab repository avatar exceeds the size limit",
            ));
        }
        body.extend_from_slice(&chunk);
    }

    let content_type = avatar_content_type(declared_content_type.as_deref(), &body)
        .ok_or_else(|| {
            bad_gateway(
                "gitlab_avatar_invalid",
                "GitLab returned an unsupported repository avatar",
            )
        })?
        .to_string();

    Ok((content_type, body))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_branch_commit(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    host_url: &str,
    auth_mode: &str,
    repository_external_id: &str,
    branch: &str,
    any_revision: bool,
) -> Result<super::BranchHead, ApiFailure> {
    let host_url = normalize_gitlab_host_url(host_url)?;
    let token = access_token(pool, encryption_key, integration_id).await?;
    let request = with_gitlab_auth(
        gitlab_http_client()?.get(format!(
            "{}/api/v4/projects/{}/repository/{}/{}",
            host_url,
            urlencoding::encode(repository_external_id),
            if any_revision { "commits" } else { "branches" },
            urlencoding::encode(branch)
        )),
        auth_mode,
        &token,
    );
    let response = send_and_classify(
        pool,
        integration_id,
        auth_mode,
        Sent {
            encryption_key,
            token: &token,
        },
        request,
        log_bad_gateway("gitlab_api_error", "Failed to resolve the GitLab branch"),
    )
    .await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Err(bad_request(
            "invalid_ref",
            format!("Branch '{branch}' was not found in the linked repository"),
        ));
    }
    if !response.status().is_success() {
        return Err(bad_gateway(
            "gitlab_api_error",
            format!(
                "GitLab returned {} while resolving the branch",
                response.status()
            ),
        ));
    }

    // A branch is read from the branches API, anything else from the commits one.
    #[derive(Deserialize)]
    struct CommitResponse {
        id: String,
        title: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Answer {
        Branch { commit: CommitResponse },
        Commit(CommitResponse),
    }
    response
        .json::<Answer>()
        .await
        .map(|answer| {
            let (Answer::Branch { commit } | Answer::Commit(commit)) = answer;
            super::BranchHead {
                sha: commit.id,
                title: commit.title.filter(|title| !title.trim().is_empty()),
            }
        })
        .map_err(log_bad_gateway(
            "gitlab_parse_error",
            "Failed to parse GitLab commit response",
        ))
}

/// Files changed from `base` (a branch or commit) to `head`, measured from
/// their merge base. `None` when GitLab timed out building the diff.
pub(crate) async fn changed_files(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    target: (&str, &str, &str),
    base: &str,
    head: &str,
) -> anyhow::Result<Option<Vec<String>>> {
    #[derive(Deserialize)]
    struct CompareResponse {
        #[serde(default)]
        diffs: Vec<CompareDiff>,
        #[serde(default)]
        compare_timeout: bool,
    }
    #[derive(Deserialize)]
    struct CompareDiff {
        new_path: String,
        old_path: String,
    }

    let (host_url, auth_mode, repository_external_id) = target;
    let host_url =
        normalize_gitlab_host_url(host_url).map_err(|(_, body)| anyhow::anyhow!(body.0.error))?;
    let token = access_token(pool, encryption_key, integration_id)
        .await
        .map_err(|(_, body)| anyhow::anyhow!(body.0.error))?;
    let client = super::scm_http_client().map_err(anyhow::Error::msg)?;
    let response = with_gitlab_auth(
        client
            .get(format!(
                "{}/api/v4/projects/{}/repository/compare",
                host_url,
                urlencoding::encode(repository_external_id)
            ))
            .query(&[("from", base), ("to", head), ("straight", "false")]),
        auth_mode,
        &token,
    )
    .send()
    .await?
    .error_for_status()?
    .json::<CompareResponse>()
    .await?;
    if response.compare_timeout {
        return Ok(None);
    }
    let mut files = Vec::with_capacity(response.diffs.len());
    for diff in response.diffs {
        if diff.old_path != diff.new_path {
            files.push(diff.old_path);
        }
        files.push(diff.new_path);
    }
    Ok(Some(files))
}

/// One GitLab commit status, posted to `POST /projects/:id/statuses/:sha`.
pub(crate) struct CommitStatus<'a> {
    pub sha: &'a str,
    pub state: &'a str,
    pub name: &'a str,
    pub git_ref: Option<&'a str>,
    pub target_url: Option<&'a str>,
    pub description: &'a str,
    /// Whether a refusal now means that the credential may not do this. Before
    /// that it may be one that passes.
    pub last_try: bool,
}

fn commit_status_incident_key(integration_id: &str, repository_external_id: &str) -> String {
    format!("commit-status:{integration_id}:{repository_external_id}")
}

/// Shows that GitLab refuses the commit statuses of one repository, which
/// otherwise only the daemon's log says. It clears when GitLab takes one
/// again, and when the credential is replaced or the source is removed.
async fn record_commit_status_refusal(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    repository_external_id: &str,
    repair_action: &str,
) -> anyhow::Result<()> {
    let repository: String = sqlx::query_scalar(
        "SELECT r.full_name FROM integration_repositories r \
         JOIN integration_installations i ON i.id = r.installation_id \
         WHERE i.integration_id = ?1 AND r.external_id = ?2",
    )
    .bind(integration_id)
    .bind(repository_external_id)
    .fetch_one(pool)
    .await?;
    incidents::open_incident(
        pool,
        IncidentInput {
            deduplication_key: &commit_status_incident_key(integration_id, repository_external_id),
            // Builds run as before; only the commit does not show them.
            severity: "warning",
            reason: "commit_status_refused",
            resource_kind: "source",
            resource_id: integration_id,
            resource_name: &format!("Build status on GitLab for {repository}"),
            repair_action,
            repair_url: &format!("/settings/integrations/{integration_id}?tab=connection"),
            audience_resource: "integrations",
            audience_action: "write",
        },
    )
    .await?;
    Ok(())
}

/// Whether people were already told that GitLab refuses the commit statuses of
/// this repository.
async fn commit_status_refusal_is_known(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    repository_external_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM operator_incidents \
         WHERE deduplication_key = ?1 AND status = 'open')",
    )
    .bind(commit_status_incident_key(
        integration_id,
        repository_external_id,
    ))
    .fetch_one(pool)
    .await
}

/// After the credential changed: whether GitLab still refuses commit statuses
/// shows with the next build.
async fn clear_commit_status_refusals(pool: &sqlx::SqlitePool, integration_id: &str) {
    let now = now_unix();
    if let Err(error) = sqlx::query(
        "UPDATE operator_incidents SET status = 'resolved', resolved_at = ?1, updated_at = ?1 \
         WHERE resource_kind = 'source' AND resource_id = ?2 AND status = 'open' \
           AND reason = 'commit_status_refused'",
    )
    .bind(now)
    .bind(integration_id)
    .execute(pool)
    .await
    {
        error!(%error, integration_id, "failed to resolve GitLab commit status incidents");
    }
}

/// The longest `ref` and `target_url` GitLab takes for a commit status
/// (<https://docs.gitlab.com/api/commits/#set-commit-pipeline-status>).
const MAX_COMMIT_STATUS_FIELD_CHARS: usize = 255;

/// Set a commit status. Needs a credential with the `api` scope whose user
/// has at least the Developer role in the project; GitLab answers 403
/// without either (<https://docs.gitlab.com/user/permissions/>).
pub(crate) async fn set_commit_status(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    host_url: &str,
    auth_mode: &str,
    repository_external_id: &str,
    status: &CommitStatus<'_>,
) -> anyhow::Result<()> {
    let host_url =
        normalize_gitlab_host_url(host_url).map_err(|(_, Json(e))| anyhow::anyhow!(e.error))?;
    let token = access_token(pool, encryption_key, integration_id)
        .await
        .map_err(|(_, Json(e))| anyhow::anyhow!(e.error))?;
    let client = super::scm_http_client().map_err(anyhow::Error::msg)?;
    let mut body = serde_json::json!({
        "state": status.state,
        "name": status.name,
        "description": status.description,
    });
    // GitLab refuses the whole status when either of these is too long, and
    // neither means anything cut short. Without them the commit still gets
    // its status: GitLab picks a ref that holds the commit, and the status
    // has no link.
    let fits = |value: &&str| value.chars().count() <= MAX_COMMIT_STATUS_FIELD_CHARS;
    if let Some(git_ref) = status.git_ref.filter(fits) {
        body["ref"] = git_ref.into();
    }
    if let Some(target_url) = status.target_url.filter(fits) {
        body["target_url"] = target_url.into();
    }
    let response = with_gitlab_auth(
        client
            .post(format!(
                "{}/api/v4/projects/{}/statuses/{}",
                host_url,
                urlencoding::encode(repository_external_id),
                urlencoding::encode(status.sha)
            ))
            .json(&body),
        auth_mode,
        &token,
    )
    .send()
    .await?;
    let http_status = response.status();
    let wait_secs = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok()?.trim().parse().ok());
    let sent = Sent {
        encryption_key,
        token: &token,
    };
    classify_authenticated_gitlab_response(pool, integration_id, auth_mode, sent, http_status)
        .await?;
    let accepted = http_status.is_success();
    let message = if accepted {
        String::new()
    } else {
        response.text().await.unwrap_or_default()
    };
    // GitLab rejects posting the state a status already has.
    if accepted
        || (http_status == reqwest::StatusCode::BAD_REQUEST
            && message.contains("Cannot transition status"))
    {
        let key = commit_status_incident_key(integration_id, repository_external_id);
        // The commit has its status whether or not this can be stored.
        if let Err(error) = incidents::resolve_incident(pool, &key).await {
            error!(%error, integration_id, "failed to resolve a GitLab commit status incident");
        }
        return Ok(());
    }
    if http_status == reqwest::StatusCode::FORBIDDEN {
        // GitLab names a missing scope in its answer. Any other 403 is about
        // what the credential's user may do in the project.
        let lacks_scope = message.contains("insufficient_scope");
        if !lacks_scope
            && !status.last_try
            && !commit_status_refusal_is_known(pool, integration_id, repository_external_id).await?
        {
            return Err(crate::commit_checks::Rejected(
                "GitLab refused the commit status; trying again in case that passes".to_string(),
            )
            .into());
        }
        let (why, repair) = if lacks_scope {
            (
                "GitLab refused the commit status; the source credential needs the api scope",
                "Give the GitLab credential the api scope",
            )
        } else {
            (
                "GitLab refused the commit status; the source credential's user needs at least \
                 the Developer role in the project, and the credential the api scope",
                "Give the credential's GitLab user the Developer role in the project, and the credential the api scope",
            )
        };
        if let Err(error) =
            record_commit_status_refusal(pool, integration_id, repository_external_id, repair).await
        {
            error!(%error, integration_id, "failed to record a GitLab commit status incident");
        }
        return Err(crate::commit_checks::Refused(why).into());
    }
    if http_status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(crate::commit_checks::RateLimited { wait_secs }.into());
    }
    Err(crate::commit_checks::failed_report(
        http_status,
        format!("GitLab returned {http_status} setting a commit status"),
    ))
}

pub(crate) async fn compare_commits(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
    target: (&str, &str, &str),
    base: &str,
    head: &str,
) -> Result<Vec<super::CommitSummary>, ApiFailure> {
    #[derive(Deserialize)]
    struct CompareResponse {
        commits: Vec<CompareCommit>,
    }
    #[derive(Deserialize)]
    struct CompareCommit {
        author_name: String,
        title: String,
    }

    let (host_url, auth_mode, repository_external_id) = target;
    let host_url = normalize_gitlab_host_url(host_url)?;
    let token = access_token(pool, encryption_key, integration_id).await?;
    let request = with_gitlab_auth(
        gitlab_http_client()?
            .get(format!(
                "{}/api/v4/projects/{}/repository/compare",
                host_url,
                urlencoding::encode(repository_external_id)
            ))
            .query(&[("from", base), ("to", head), ("straight", "true")]),
        auth_mode,
        &token,
    );
    let response = send_and_classify(
        pool,
        integration_id,
        auth_mode,
        Sent {
            encryption_key,
            token: &token,
        },
        request,
        log_bad_gateway("gitlab_api_error", "Failed to compare repository revisions"),
    )
    .await?;
    if !response.status().is_success() {
        return Err(bad_gateway(
            "gitlab_api_error",
            format!(
                "GitLab returned {} while comparing revisions",
                response.status()
            ),
        ));
    }
    response
        .json::<CompareResponse>()
        .await
        .map(|response| {
            response
                .commits
                .into_iter()
                .map(|commit| super::CommitSummary {
                    title: commit.title,
                    author: commit.author_name,
                })
                .collect()
        })
        .map_err(log_bad_gateway(
            "gitlab_parse_error",
            "Failed to read repository comparison",
        ))
}

fn normalize_gitlab_host_url(raw: &str) -> Result<String, ApiFailure> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|_| bad_request("invalid_input", "host_url must be an https origin"))?;
    let transport_allowed = parsed.scheme() == "https"
        || (parsed.scheme() == "http"
            && match parsed.host() {
                Some(url::Host::Ipv4(a)) => a.is_loopback(),
                Some(url::Host::Ipv6(a)) => a.is_loopback(),
                _ => false,
            });
    if !transport_allowed
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return Err(bad_request(
            "invalid_input",
            "host_url must be an https origin without credentials, a path, query, or fragment; http is allowed only for literal loopback addresses",
        ));
    }
    Ok(parsed.origin().ascii_serialization())
}

fn oauth_callback_url(redirect_url: &str) -> Result<String, ApiFailure> {
    let parsed = url::Url::parse(redirect_url)
        .map_err(|_| bad_request("invalid_redirect_url", "redirect_url is not a valid URL"))?;
    Ok(format!(
        "{}/v1/integrations/gitlab/callback",
        parsed.origin().ascii_serialization()
    ))
}

fn git_checkout_request_allowed(
    method: &Method,
    git_path: &str,
    query: Option<&str>,
    content_type: Option<&str>,
    full_name: &str,
) -> bool {
    match *method {
        Method::GET => {
            git_path == format!("{full_name}.git/info/refs")
                && query == Some("service=git-upload-pack")
        }
        Method::POST => {
            git_path == format!("{full_name}.git/git-upload-pack")
                && query.is_none()
                && content_type == Some("application/x-git-upload-pack-request")
        }
        _ => false,
    }
}

/// Sync a GitLab integration by refreshing repositories for all installations.
///
/// For GitLab, "installations" correspond to authorized users/accounts. Sync
/// re-fetches accessible projects and upserts them into `integration_repositories`.
pub(crate) async fn perform_sync_installations(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    integration_id: &str,
) -> Result<Vec<IntegrationInstallation>, ApiFailure> {
    let row =
        sqlx::query("SELECT provider, host_url, auth_mode, status FROM integrations WHERE id = ?1")
            .bind(integration_id)
            .fetch_optional(pool)
            .await
            .map_err(map_store_error("Failed to fetch integration"))?
            .ok_or_else(|| not_found("not_found", "Integration not found"))?;

    if row.get::<String, _>("provider") != "gitlab" {
        return Err(bad_request(
            "invalid_provider",
            "Integration is not a GitLab integration",
        ));
    }
    if row.get::<String, _>("status") != "active" {
        return Err(conflict(
            "integration_inactive",
            "Integration is not active",
        ));
    }

    let host_url = normalize_gitlab_host_url(&row.get::<String, _>("host_url"))?;
    let auth_mode: String = row.get("auth_mode");
    let token = access_token(pool, encryption_key, integration_id).await?;

    let installation_rows = sqlx::query(
        "SELECT * FROM integration_installations WHERE integration_id = ?1 ORDER BY created_at DESC",
    )
    .bind(integration_id)
    .fetch_all(pool)
    .await
    .map_err(map_store_error("Failed to list installations"))?;

    let installations: Vec<IntegrationInstallation> =
        installation_rows.iter().map(row_to_installation).collect();
    if installations.is_empty() {
        return Ok(installations);
    }

    let http_client = gitlab_http_client()?;
    let now = now_unix();
    for inst in &installations {
        sync_gitlab_projects(
            http_client,
            pool,
            integration_id,
            &host_url,
            &inst.id,
            GitLabProjectSyncAuth {
                token: &token,
                mode: &auth_mode,
                encryption_key,
            },
            now,
        )
        .await?;
    }

    Ok(installations)
}

/// `POST /v1/integrations/gitlab/start` — create GitLab integration (OAuth or token mode).
///
/// - **OAuth mode**: user provides client_id + client_secret from their GitLab application.
/// - **Token mode**: user provides a personal/group access token.
///
/// Both modes support gitlab.com and self-managed instances (host_url).
pub async fn gitlab_start(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<GitLabStartRequest>,
) -> ApiResult<GitLabCompleteResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "write").await?;
    let pool = &state.db;
    require_remote_mode(pool).await?;

    let GitLabStartRequest {
        host_url,
        auth_mode,
        client_id,
        client_secret,
        access_token,
    } = req;
    let host_url = normalize_gitlab_host_url(&host_url)?;
    let credentials = match auth_mode {
        IntegrationAuthMode::OauthApp => GitLabCredentials::OauthApp {
            client_id: required_gitlab_value(client_id, "client_id")?,
            client_secret: Zeroizing::new(required_gitlab_value(client_secret, "client_secret")?),
        },
        IntegrationAuthMode::PersonalToken => GitLabCredentials::PersonalToken {
            access_token: Zeroizing::new(required_gitlab_value(access_token, "access_token")?),
        },
        IntegrationAuthMode::GithubApp | IntegrationAuthMode::LocalPath => {
            return Err(bad_request(
                "invalid_input",
                "GitLab supports oauth_app or personal_token authentication",
            ));
        }
    };

    let client = gitlab_http_client()?;
    let api_base = format!("{host_url}/api/v4");

    let (display_name, username) = match &credentials {
        GitLabCredentials::PersonalToken { access_token } => {
            // The same checks as for a token that replaces this one. A
            // token GitLab refuses or cannot describe (before 15.5) goes on
            // to `GET /user`, whose answer decides as before.
            if let Ok(metadata) = probe_personal_token(&host_url, access_token).await {
                let expires_at = personal_token_expiry(metadata.expires_at.as_deref());
                if metadata.revoked
                    || !metadata.active
                    || expires_at.is_some_and(|expiry| expiry <= now_unix())
                {
                    return Err(bad_request(
                        "gitlab_auth_failed",
                        "The GitLab access token is not active",
                    ));
                }
                if !metadata.reads_projects_and_code() {
                    return Err(bad_request(
                        "gitlab_scope_missing",
                        "The token needs read_api and read_repository access",
                    ));
                }
            }
            let resp = client
                .get(format!("{api_base}/user"))
                .header("PRIVATE-TOKEN", access_token.as_str())
                .header("User-Agent", "oore-ci")
                .send()
                .await
                .map_err(log_bad_gateway(
                    "gitlab_api_error",
                    "Failed to communicate with GitLab",
                ))?;
            if !resp.status().is_success() {
                return Err(bad_request(
                    "gitlab_auth_failed",
                    format!(
                        "GitLab authentication failed ({}). Check your access token.",
                        resp.status()
                    ),
                ));
            }
            let user: GitLabUser = resp.json().await.map_err(log_bad_gateway(
                "gitlab_parse_error",
                "Failed to parse GitLab response",
            ))?;
            let display = user.name.unwrap_or_else(|| user.username.clone());
            (display, user.username)
        }
        GitLabCredentials::OauthApp { .. } => {
            // For OAuth mode, validate the host is reachable; some self-managed
            // instances restrict /version with 401/403, which still confirms reachability.
            let resp = client
                .get(format!("{api_base}/version"))
                .header("User-Agent", "oore-ci")
                .send()
                .await
                .map_err(log_bad_gateway(
                    "gitlab_api_error",
                    "Failed to communicate with GitLab",
                ))?;
            let status = resp.status();
            if !(status.is_success()
                || matches!(
                    status,
                    reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
                ))
            {
                return Err(bad_gateway(
                    "gitlab_unreachable",
                    "GitLab instance is unreachable or returned an error",
                ));
            }
            let display = if status.is_success() {
                #[derive(Deserialize)]
                struct GitLabVersion {
                    version: String,
                }
                match resp.json::<GitLabVersion>().await {
                    Ok(v) => format!("GitLab {}", v.version),
                    Err(e) => {
                        warn!(error = %e, "failed to parse GitLab version response (non-fatal)");
                        "GitLab".to_string()
                    }
                }
            } else {
                "GitLab".to_string()
            };
            (display, "oauth".to_string())
        }
    };

    let now = now_unix();
    let integration_id = Uuid::new_v4().to_string();
    let full_display_name = format!("{display_name} ({host_url})");
    let integration_status = if auth_mode == IntegrationAuthMode::OauthApp {
        "inactive"
    } else {
        "active"
    };

    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(map_store_error("Failed to create integration"))?;
    sqlx::query(
        "INSERT INTO integrations (id, provider, host_url, auth_mode, status, display_name, created_by, created_at, updated_at) \
         VALUES (?1, 'gitlab', ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
    )
    .bind(&integration_id)
    .bind(&host_url)
    .bind(auth_mode.to_string())
    .bind(integration_status)
    .bind(&full_display_name)
    .bind(&auth.0.user_id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(map_store_error("Failed to create integration"))?;

    match &credentials {
        GitLabCredentials::PersonalToken { access_token } => {
            let encrypted = crypto::encrypt_api(
                access_token,
                &state.encryption_key,
                "Failed to encrypt credentials",
            )?;
            upsert_credential(
                &mut *tx,
                &integration_id,
                "access_token",
                &encrypted,
                None,
                now,
            )
            .await
            .map_err(map_store_error("Failed to store credentials"))?;
            let inst_id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO integration_installations (id, integration_id, external_id, account_name, account_type, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, 'user', ?5, ?5)",
            )
            .bind(&inst_id)
            .bind(&integration_id)
            .bind(&username)
            .bind(&username)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(map_store_error("Failed to create installation"))?;

            tx.commit()
                .await
                .map_err(map_store_error("Failed to create integration"))?;

            if let Err(error) = probe_and_update_personal_token(
                pool,
                &integration_id,
                &host_url,
                access_token,
                None,
                now,
                None,
            )
            .await
            {
                error!(%error, "failed to record initial GitLab credential health");
            }

            if let Err(e) = sync_gitlab_projects(
                client,
                pool,
                &integration_id,
                &host_url,
                &inst_id,
                GitLabProjectSyncAuth {
                    token: access_token,
                    mode: "personal_token",
                    encryption_key: &state.encryption_key,
                },
                now,
            )
            .await
            {
                error!(error = ?e, "failed to sync GitLab projects (non-fatal)");
            }
        }
        GitLabCredentials::OauthApp {
            client_id,
            client_secret,
        } => {
            for (cred_type, value) in [
                ("oauth_client_id", client_id.as_str()),
                ("oauth_client_secret", client_secret.as_str()),
            ] {
                let encrypted = crypto::encrypt_api(
                    value,
                    &state.encryption_key,
                    "Failed to encrypt credentials",
                )?;
                upsert_credential(&mut *tx, &integration_id, cred_type, &encrypted, None, now)
                    .await
                    .map_err(map_store_error("Failed to store credentials"))?;
            }
            tx.commit()
                .await
                .map_err(map_store_error("Failed to create integration"))?;
        }
    }

    let details = serde_json::json!({
        "provider": "gitlab",
        "host_url": host_url,
        "auth_mode": auth_mode.to_string(),
        "display_name": full_display_name,
        "created_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "integration_created",
        "integration",
        Some(&integration_id),
        Some(&details),
    )
    .await;

    info!(
        integration_id = %integration_id,
        host = %host_url,
        mode = %auth_mode,
        status = %integration_status,
        "GitLab integration created"
    );

    Ok(Json(GitLabCompleteResponse {
        integration: Integration {
            id: integration_id,
            provider: "gitlab".to_string(),
            host_url,
            auth_mode: auth_mode.to_string(),
            status: integration_status.to_string(),
            status_reason: None,
            status_checked_at: None,
            display_name: Some(full_display_name),
            app_id: None,
            app_slug: None,
            created_by: auth.0.user_id,
            created_at: now,
            updated_at: now,
        },
    }))
}

struct GitLabProjectSyncAuth<'a> {
    token: &'a str,
    mode: &'a str,
    encryption_key: &'a [u8],
}

async fn sync_gitlab_projects(
    client: &reqwest::Client,
    pool: &sqlx::SqlitePool,
    integration_id: &str,
    host_url: &str,
    installation_id: &str,
    auth: GitLabProjectSyncAuth<'_>,
    now: i64,
) -> Result<(), ApiFailure> {
    let GitLabProjectSyncAuth {
        token,
        mode: auth_mode,
        encryption_key,
    } = auth;
    let host_url = normalize_gitlab_host_url(host_url)?;
    let api_base = format!("{host_url}/api/v4");

    #[derive(Deserialize)]
    struct GitLabProject {
        id: i64,
        path_with_namespace: String,
        default_branch: Option<String>,
        visibility: Option<String>,
        web_url: Option<String>,
        avatar_url: Option<String>,
        namespace: Option<GitLabNamespace>,
    }

    #[derive(Deserialize)]
    struct GitLabNamespace {
        kind: Option<String>,
        avatar_url: Option<String>,
    }
    impl GitLabNamespace {
        /// The avatar Oore can show for the namespace's projects. GitLab's
        /// API serves a group's avatar (`GET /groups/:id/avatar`) and has
        /// nothing that serves a user's.
        fn shown_avatar(&self) -> Option<&String> {
            self.avatar_url
                .as_ref()
                .filter(|_| self.kind.as_deref() != Some("user"))
        }
    }

    let mut projects = Vec::new();
    let mut page = 1usize;
    loop {
        let req_builder = with_gitlab_auth(
            client.get(format!(
                "{api_base}/projects?membership=true&per_page=100&simple=true&page={page}"
            )),
            auth_mode,
            token,
        );
        let resp = send_and_classify(
            pool,
            integration_id,
            auth_mode,
            Sent {
                encryption_key,
                token,
            },
            req_builder,
            log_bad_gateway("gitlab_api_error", "Failed to list GitLab projects"),
        )
        .await?;
        if !resp.status().is_success() {
            return Err(bad_gateway(
                "gitlab_api_error",
                format!("GitLab returned {}", resp.status()),
            ));
        }

        let next_page = resp
            .headers()
            .get("x-next-page")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|next| *next > page);
        let mut response_projects: Vec<GitLabProject> = resp.json().await.map_err(|e| {
            error!(error = %e, page, "failed to parse GitLab projects");
            bad_gateway("gitlab_parse_error", "Failed to parse GitLab response")
        })?;
        projects.append(&mut response_projects);

        let Some(next_page) = next_page else { break };
        page = next_page;
    }

    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(map_store_error("Failed to sync projects"))?;

    for project in &projects {
        let is_private = project.visibility.as_deref() != Some("public");
        sqlx::query(
            "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, default_branch, is_private, html_url, avatar_url, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9) \
             ON CONFLICT(installation_id, external_id) DO UPDATE SET \
             full_name = excluded.full_name, default_branch = excluded.default_branch, \
             is_private = excluded.is_private, html_url = excluded.html_url, avatar_url = excluded.avatar_url, updated_at = excluded.updated_at",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(installation_id)
        .bind(project.id.to_string())
        .bind(&project.path_with_namespace)
        .bind(&project.default_branch)
        .bind(i32::from(is_private))
        .bind(&project.web_url)
        .bind(
            project
                .avatar_url
                .as_ref()
                .or_else(|| project.namespace.as_ref().and_then(|ns| ns.shown_avatar())),
        )
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_store_error("Failed to store project"))?;
    }

    let external_ids: Vec<String> = projects.iter().map(|p| p.id.to_string()).collect();
    let repository_ids = sqlx::query_scalar::<_, String>(
        "SELECT id FROM integration_repositories \
         WHERE installation_id = ?1 \
           AND external_id NOT IN (SELECT value FROM json_each(?2))",
    )
    .bind(installation_id)
    .bind(serde_json::json!(external_ids).to_string())
    .fetch_all(&mut *tx)
    .await
    .map_err(map_store_error("Failed to clean up stale repositories"))?;
    super::cleanup_removed_repositories(&mut tx, &repository_ids)
        .await
        .map_err(map_store_error("Failed to clean up stale repositories"))?;

    tx.commit()
        .await
        .map_err(map_store_error("Failed to sync projects"))?;
    info!(project_count = projects.len(), "GitLab projects synced");
    Ok(())
}

/// `POST /v1/integration-repositories/{id}/gitlab-webhook-secret` — generate
/// or rotate the one-time-revealed webhook token for one GitLab repository.
pub async fn rotate_repository_webhook_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(repository_id): Path<String>,
) -> ApiResult<GitLabRepositoryWebhookSecretResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "write").await?;
    let pool = &state.db;
    require_remote_mode(pool).await?;

    let repository = sqlx::query(
        "SELECT i.id AS integration_id, r.full_name \
         FROM integration_repositories r \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         JOIN integrations i ON i.id = inst.integration_id \
         WHERE r.id = ?1 AND i.provider = 'gitlab' AND i.status = 'active'",
    )
    .bind(&repository_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to rotate webhook token"))?
    .ok_or_else(|| not_found("not_found", "Active GitLab repository not found"))?;

    let integration_id: String = repository.get("integration_id");
    let full_name: String = repository.get("full_name");
    let webhook_secret = format!("oore_{}", generate_token());
    let encrypted_secret = crypto::encrypt_api(
        &webhook_secret,
        &state.encryption_key,
        "Failed to rotate webhook token",
    )?;
    let now = now_unix();
    sqlx::query(
        "INSERT INTO integration_repository_webhook_secrets \
         (repository_id, encrypted_secret, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?3) \
         ON CONFLICT(repository_id) DO UPDATE SET \
         encrypted_secret = excluded.encrypted_secret, updated_at = excluded.updated_at",
    )
    .bind(&repository_id)
    .bind(&encrypted_secret)
    .bind(now)
    .execute(pool)
    .await
    .map_err(map_store_error("Failed to rotate webhook token"))?;

    super::webhooks::invalidate_webhook_secret_cache(super::webhooks::WebhookProvider::Gitlab)
        .await;

    let details = serde_json::json!({
        "integration_id": integration_id,
        "repository_id": repository_id,
        "repository_full_name": full_name,
        "rotated_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "gitlab_repository_webhook_secret_rotated",
        "integration_repository",
        Some(&repository_id),
        Some(&details),
    )
    .await;

    Ok(Json(GitLabRepositoryWebhookSecretResponse {
        repository_id,
        webhook_secret,
        rotated_at: now,
    }))
}

/// A Git request that may take `time_limit` as long as GitLab keeps sending.
fn git_transfer(
    method: Method,
    url: url::Url,
    time_limit: std::time::Duration,
) -> Result<reqwest::RequestBuilder, ApiFailure> {
    let client = super::scm_transfer_client().map_err(log_internal_err(
        "http_client_error",
        "Failed to create GitLab client",
    ))?;
    Ok(client.request(method, url).timeout(time_limit))
}

/// Stream Git smart-HTTP through the daemon so runner jobs can clone private
/// repositories without SCM credentials entering build snapshots or logs.
pub async fn proxy_git_checkout(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id, git_path)): Path<(String, String, String)>,
    runner_auth: RunnerAuth,
    method: Method,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiFailure> {
    runner_auth.require(&runner_id)?;
    if !matches!(method, Method::GET | Method::POST)
        || git_path
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
        || git_path.contains('\\')
    {
        return Err(bad_request(
            "invalid_git_request",
            "Invalid Git checkout request",
        ));
    }

    let pool = &state.db;
    let row = sqlx::query(
        "SELECT i.id AS integration_id, i.host_url, i.auth_mode, r.full_name, \
                COALESCE(json_extract(b.config_snapshot, '$.timeout_secs'), ?3) AS timeout_secs \
         FROM builds b \
         JOIN integration_repositories r \
           ON r.id = json_extract(b.config_snapshot, '$.repository_id') \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         JOIN integrations i ON i.id = inst.integration_id \
         WHERE b.id = ?1 AND b.runner_id = ?2 AND b.status = 'running' AND i.provider = 'gitlab' \
         AND i.status = 'active' \
         AND EXISTS (SELECT 1 FROM integration_credentials c \
                     WHERE c.integration_id = i.id AND c.credential_type = 'access_token')",
    )
    .bind(&job_id)
    .bind(&runner_id)
    .bind(crate::background::DEFAULT_BUILD_TIMEOUT_SECS)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to resolve checkout"))?
    .ok_or_else(|| not_found("checkout_not_found", "GitLab checkout not found"))?;

    let host_url = normalize_gitlab_host_url(&row.get::<String, _>("host_url"))?;
    let integration_id: String = row.get("integration_id");
    let auth_mode: String = row.get("auth_mode");
    let full_name: String = row.get("full_name");
    // A checkout never outlasts its build.
    let time_limit =
        std::time::Duration::from_secs(row.get::<i64, _>("timeout_secs").max(1) as u64);

    if !git_checkout_request_allowed(
        &method,
        &git_path,
        query.as_deref(),
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        &full_name,
    ) {
        return Err(forbidden(
            "checkout_path_forbidden",
            "Git checkout request does not match the assigned repository",
        ));
    }

    let token = access_token(pool, &state.encryption_key, &integration_id).await?;
    let mut upstream = url::Url::parse(&host_url)
        .map_err(|_| internal_err("invalid_host", "GitLab host is invalid"))?;
    upstream
        .path_segments_mut()
        .map_err(|_| internal_err("invalid_host", "GitLab host is invalid"))?
        .extend(git_path.split('/'));
    upstream.set_query(query.as_deref());

    let basic = base64::engine::general_purpose::STANDARD.encode(format!("oauth2:{token}"));
    let mut request = git_transfer(method, upstream, time_limit)?
        .header("Authorization", format!("Basic {basic}"))
        .header("User-Agent", "oore-ci");
    if headers.get("content-type").is_some() {
        request = request.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }
    for name in ["accept", "content-type", "git-protocol"] {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }

    let response = send_and_classify(
        pool,
        &integration_id,
        &auth_mode,
        Sent {
            encryption_key: &state.encryption_key,
            token: &token,
        },
        request,
        log_bad_gateway("gitlab_checkout_failed", "GitLab checkout failed"),
    )
    .await?;
    if response.status().is_redirection() {
        return Err(bad_gateway(
            "gitlab_redirect_rejected",
            "GitLab checkout host redirected unexpectedly",
        ));
    }

    let mut downstream = Response::builder().status(response.status());
    for name in ["content-type", "cache-control", "etag", "expires", "pragma"] {
        if let Some(value) = response.headers().get(name) {
            downstream = downstream.header(name, value);
        }
    }
    downstream
        .body(Body::from_stream(response.bytes_stream()))
        .map_err(log_internal_err(
            "response_error",
            "Failed to stream checkout",
        ))
}

async fn personal_token_source(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
) -> Result<String, ApiFailure> {
    let row = sqlx::query(
        "SELECT host_url, auth_mode FROM integrations WHERE id = ?1 AND provider = 'gitlab'",
    )
    .bind(integration_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to load the GitLab source"))?
    .ok_or_else(|| not_found("not_found", "GitLab source not found"))?;
    if row.get::<String, _>("auth_mode") != "personal_token" {
        return Err(bad_request(
            "invalid_auth_mode",
            "This action is available only for a GitLab personal access token",
        ));
    }
    Ok(row.get("host_url"))
}

/// `POST /v1/integrations/{id}/gitlab-token/check` — check a saved GitLab PAT.
pub async fn check_personal_token(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(integration_id): Path<String>,
) -> ApiResult<GitLabCredentialStatusResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "read").await?;
    let pool = &state.db;
    require_remote_mode(pool).await?;
    let host_url = personal_token_source(pool, &integration_id).await?;
    let token = access_token(pool, &state.encryption_key, &integration_id).await?;
    let known_expiry: Option<i64> = sqlx::query_scalar(
        "SELECT expires_at FROM integration_credentials \
         WHERE integration_id = ?1 AND credential_type = 'access_token'",
    )
    .bind(&integration_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to load source credentials"))?
    .flatten();
    let now = now_unix();

    let (status, expires_at) = probe_and_update_personal_token(
        pool,
        &integration_id,
        &host_url,
        &token,
        known_expiry,
        now,
        None,
    )
    .await
    .map_err(map_store_error("Failed to store source credential status"))?;

    Ok(Json(GitLabCredentialStatusResponse {
        status: status.to_string(),
        expires_at,
        checked_at: now,
    }))
}

/// `PUT /v1/integrations/{id}/gitlab-token` — replace a saved GitLab PAT.
pub async fn replace_personal_token(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(integration_id): Path<String>,
    Json(req): Json<ReplaceGitLabTokenRequest>,
) -> ApiResult<GitLabCredentialStatusResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "write").await?;
    let pool = &state.db;
    require_remote_mode(pool).await?;
    let host_url = personal_token_source(pool, &integration_id).await?;
    let token = req.access_token.trim();
    if token.is_empty() {
        return Err(bad_request("invalid_input", "access_token is required"));
    }

    let probe_failed = |unavailable: &'static str| {
        move |err| match err {
            GitLabPersonalTokenProbeError::Rejected => {
                bad_request("gitlab_auth_failed", "GitLab rejected the new access token")
            }
            GitLabPersonalTokenProbeError::Unavailable => {
                bad_gateway("gitlab_unavailable", unavailable)
            }
        }
    };
    let metadata = probe_personal_token(&host_url, token)
        .await
        .map_err(probe_failed(
            "GitLab could not validate the new access token",
        ))?;
    let now = now_unix();
    let expires_at = personal_token_expiry(metadata.expires_at.as_deref());
    if metadata.revoked || !metadata.active || expires_at.is_some_and(|expiry| expiry <= now) {
        return Err(bad_request(
            "gitlab_auth_failed",
            "The new GitLab access token is not active",
        ));
    }
    if !metadata.reads_projects_and_code() {
        return Err(bad_request(
            "gitlab_scope_missing",
            "The new token needs read_api and read_repository access",
        ));
    }

    let username = personal_token_username(&host_url, token)
        .await
        .map_err(probe_failed("GitLab could not validate the token owner"))?;
    let saved_account: String = sqlx::query_scalar(
        "SELECT account_name FROM integration_installations \
         WHERE integration_id = ?1 ORDER BY created_at LIMIT 1",
    )
    .bind(&integration_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error(
        "Failed to validate the GitLab source account",
    ))?
    .ok_or_else(|| {
        conflict(
            "missing_source_account",
            "The GitLab source has no saved account identity",
        )
    })?;
    if saved_account != username {
        return Err(conflict(
            "gitlab_account_mismatch",
            "The new token belongs to a different GitLab account",
        ));
    }

    let encrypted = crypto::encrypt_api(
        token,
        &state.encryption_key,
        "Failed to encrypt the new access token",
    )?;
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(map_store_error("Failed to replace the GitLab access token"))?;
    let replaced = sqlx::query(
        "UPDATE integration_credentials \
         SET encrypted_value = ?1, expires_at = ?2, updated_at = ?3 \
         WHERE integration_id = ?4 AND credential_type = 'access_token'",
    )
    .bind(encrypted)
    .bind(expires_at)
    .bind(now)
    .bind(&integration_id)
    .execute(&mut *tx)
    .await
    .map_err(map_store_error("Failed to replace the GitLab access token"))?;
    if replaced.rows_affected() != 1 {
        return Err(conflict(
            "missing_credentials",
            "The GitLab source has no saved access token",
        ));
    }
    sqlx::query("UPDATE integrations SET status = 'active', status_reason = NULL, updated_at = ?1 WHERE id = ?2")
        .bind(now)
        .bind(&integration_id)
        .execute(&mut *tx)
        .await
        .map_err(map_store_error("Failed to replace the GitLab access token"))?;
    tx.commit()
        .await
        .map_err(map_store_error("Failed to replace the GitLab access token"))?;
    if let Err(error) =
        record_credential_health(pool, &integration_id, "personal_token", "valid").await
    {
        error!(%error, integration_id, "failed to resolve GitLab credential incident");
    }
    clear_commit_status_refusals(pool, &integration_id).await;

    let details = serde_json::json!({
        "provider": "gitlab",
        "auth_mode": "personal_token",
        "expires_at": expires_at,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "integration_credential_replaced",
        "integration",
        Some(&integration_id),
        Some(&details),
    )
    .await;

    Ok(Json(GitLabCredentialStatusResponse {
        status: "valid".to_string(),
        expires_at,
        checked_at: now,
    }))
}

/// Encrypted payload stored in the `state` query parameter for GitLab OAuth.
#[derive(Debug, Serialize, Deserialize)]
struct GitLabOAuthState {
    integration_id: String,
    user_id: String,
    redirect_url: String,
    callback_url: String,
    created_at: i64,
}

/// `POST /v1/integrations/gitlab/authorize` — generate GitLab OAuth authorize URL.
///
/// The user calls this after `gitlab_start` with `oauth_app` mode. Builds the
/// authorization URL with the stored client_id and returns it.
pub async fn gitlab_authorize(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<GitLabAuthorizeRequest>,
) -> ApiResult<GitLabAuthorizeResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "write").await?;

    if req.integration_id.is_empty() {
        return Err(bad_request("invalid_input", "integration_id is required"));
    }
    if req.redirect_url.is_empty() {
        return Err(bad_request("invalid_input", "redirect_url is required"));
    }

    let allowed_origins = state.allowed_origins.read().await.clone();
    validate_redirect_origin(&req.redirect_url, &allowed_origins)?;

    let pool = &state.db;
    require_remote_mode(pool).await?;

    let row = sqlx::query("SELECT auth_mode, status, host_url FROM integrations WHERE id = ?1")
        .bind(&req.integration_id)
        .fetch_optional(pool)
        .await
        .map_err(map_store_error("Failed to fetch integration"))?
        .ok_or_else(|| not_found("not_found", "Integration not found"))?;

    let host_url = normalize_gitlab_host_url(&row.get::<String, _>("host_url"))?;
    if row.get::<String, _>("auth_mode") != "oauth_app" {
        return Err(bad_request(
            "invalid_auth_mode",
            "Integration is not OAuth mode",
        ));
    }
    if !matches!(
        row.get::<String, _>("status").as_str(),
        "inactive" | "active" | "error"
    ) {
        return Err(conflict(
            "invalid_source_state",
            "The GitLab source cannot start authorization from its current state",
        ));
    }

    let creds = load_decrypted_credentials(
        pool,
        &state.encryption_key,
        &req.integration_id,
        &["oauth_client_id"],
    )
    .await
    .map_err(log_internal_err(
        "encryption_error",
        "Failed to decrypt credentials",
    ))?;
    let client_id = creds
        .get("oauth_client_id")
        .ok_or_else(|| internal_err("missing_credentials", "OAuth client_id not found"))?;

    // The browser reaches the callback through the validated frontend proxy,
    // not necessarily through the daemon's own public URL.
    let callback_url = oauth_callback_url(&req.redirect_url)?;
    let oauth_state = GitLabOAuthState {
        integration_id: req.integration_id.clone(),
        user_id: auth.0.user_id.clone(),
        redirect_url: req.redirect_url,
        callback_url: callback_url.clone(),
        created_at: now_unix(),
    };
    let state_token = seal_token(&oauth_state, &state.encryption_key).map_err(log_internal_err(
        "encryption_error",
        "Failed to create state token",
    ))?;
    register_pending_oauth_state(&state_token, &req.integration_id, &auth.0.user_id).await;

    let authorize_url = format!(
        "{}/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&state={}&scope=api+read_repository",
        host_url,
        urlencoding::encode(client_id),
        urlencoding::encode(&callback_url),
        state_token,
    );
    info!(integration_id = %req.integration_id, "GitLab OAuth authorize URL generated");
    Ok(Json(GitLabAuthorizeResponse { authorize_url }))
}

#[derive(Deserialize)]
pub struct GitLabCallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// `GET /v1/integrations/gitlab/callback?code=...&state=...`
///
/// GitLab redirects here after the user authorizes. Exchanges the code for
/// tokens, stores them, and redirects back to the frontend.
pub async fn gitlab_callback(
    State(state): State<Arc<AppState>>,
    Query(params): Query<GitLabCallbackQuery>,
) -> Response {
    let err_html = |title: &str, body: &str| Html(error_page(title, body)).into_response();

    if require_remote_mode(&state.db).await.is_err() {
        return err_html(
            "Remote mode required",
            "GitLab integration setup is available only when remote mode is enabled.",
        );
    }

    if let Some(ref err) = params.error {
        let desc = params
            .error_description
            .as_deref()
            .unwrap_or("Unknown error");
        warn!(error = %err, description = %desc, "GitLab OAuth error");
        return err_html(
            "GitLab Authorization Failed",
            &format!("GitLab returned an error: {desc}"),
        );
    }

    let Some(code) = params.code.filter(|c| !c.is_empty()) else {
        return err_html(
            "Missing code",
            "GitLab did not provide an authorization code. Please try again.",
        );
    };
    let Some(state_token) = params.state.filter(|s| !s.is_empty()) else {
        return err_html(
            "Missing state",
            "State parameter is missing. Please try again.",
        );
    };

    let expired_msg = "The authorization link has expired. Please go back and start again.";
    let oauth_state: GitLabOAuthState = match open_token(
        &state_token,
        &state.encryption_key,
        STATE_MAX_AGE_SECS,
        |state: &GitLabOAuthState| state.created_at,
        "state token expired",
    ) {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "invalid GitLab callback state token");
            return err_html("Invalid or expired link", expired_msg);
        }
    };
    let Some(pending_state) = consume_pending_oauth_state(&state_token).await.filter(|p| {
        p.integration_id == oauth_state.integration_id && p.user_id == oauth_state.user_id
    }) else {
        warn!("replayed or unissued GitLab callback state token");
        return err_html("Invalid or expired link", expired_msg);
    };
    if current_integration_writer(&state, &state.db, &pending_state.user_id)
        .await
        .is_none()
    {
        warn!(user_id = %pending_state.user_id, "GitLab callback initiator is no longer authorized");
        return err_html(
            "Authorization expired",
            "The user who started this authorization is no longer authorized. Please start again.",
        );
    }

    let allowed_origins = state.allowed_origins.read().await.clone();
    if validate_redirect_origin(&oauth_state.redirect_url, &allowed_origins).is_err() {
        warn!(redirect_url = %oauth_state.redirect_url, "callback redirect_url does not match configured origin");
        return err_html(
            "Invalid redirect",
            "The redirect URL does not match the configured frontend origin.",
        );
    }

    match exchange_gitlab_code(
        &state.db,
        &state.encryption_key,
        &code,
        &oauth_state.integration_id,
        &oauth_state.callback_url,
    )
    .await
    {
        Ok(()) => {
            info!(integration_id = %oauth_state.integration_id, "GitLab OAuth flow completed successfully");
            let sep = if oauth_state.redirect_url.contains('?') {
                "&"
            } else {
                "?"
            };
            Redirect::to(&format!(
                "{}{}gitlab=success&integration_id={}",
                oauth_state.redirect_url, sep, oauth_state.integration_id
            ))
            .into_response()
        }
        Err(msg) => {
            error!(error = %msg, "GitLab OAuth token exchange failed");
            err_html(
                "Authorization failed",
                &format!("Failed to complete GitLab authorization: {msg}. Please try again."),
            )
        }
    }
}

/// The account name older versions saved when GitLab did not say who signed
/// in.
const UNKNOWN_OAUTH_ACCOUNT: &str = "oauth-user";

/// Checks that `user` may reconnect a source, because a second account would
/// list every repository again beside the first's. Returns the installation to
/// rename when it is saved under a name the account no longer has.
///
/// Only usernames are saved, so a new name is accepted when GitLab says the
/// saved one is this same account, or that nobody has it any more.
async fn check_oauth_account(
    pool: &sqlx::SqlitePool,
    client: &reqwest::Client,
    host_url: &str,
    access_token: &str,
    integration_id: &str,
    user: &GitLabUser,
) -> Result<Option<String>, String> {
    // The account that connected last comes first. Older versions could save
    // more than one.
    let saved: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, external_id FROM integration_installations \
         WHERE integration_id = ?1 ORDER BY updated_at DESC, created_at DESC",
    )
    .bind(integration_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to check the source's account: {e}"))?;
    let username = &user.username;
    if saved.iter().any(|(_, name)| name == username) {
        return Ok(None);
    }
    let Some((installation_id, saved_name)) = saved.into_iter().next() else {
        return Ok(None);
    };
    if saved_name != UNKNOWN_OAUTH_ACCOUNT {
        let holders: Vec<GitLabUser> = async {
            client
                .get(format!("{host_url}/api/v4/users"))
                .query(&[("username", saved_name.as_str())])
                .header("Authorization", format!("Bearer {access_token}"))
                .header("User-Agent", "oore-ci")
                .send()
                .await?
                .error_for_status()?
                .json()
                .await
        }
        .await
        .map_err(|e: reqwest::Error| {
            format!("Failed to check whether '{saved_name}' is now '{username}' on GitLab: {e}")
        })?;
        if holders.iter().any(|holder| holder.id != user.id) {
            return Err(format!(
                "This source is connected as '{saved_name}', not '{username}'. Sign in to GitLab as '{saved_name}', or add '{username}' as a new source"
            ));
        }
        info!(
            integration_id,
            saved_name, username, "GitLab account has a new username"
        );
    }
    Ok(Some(installation_id))
}

/// Exchange a GitLab authorization code for access + refresh tokens.
///
/// Stores both tokens encrypted, activates the integration, creates an
/// installation entry, and syncs projects.
async fn exchange_gitlab_code(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    code: &str,
    integration_id: &str,
    callback_url: &str,
) -> Result<(), String> {
    let row = sqlx::query("SELECT host_url, auth_mode, status FROM integrations WHERE id = ?1")
        .bind(integration_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("Failed to fetch integration: {e}"))?
        .ok_or_else(|| "Integration not found".to_string())?;

    if row.get::<String, _>("auth_mode") != "oauth_app"
        || !matches!(
            row.get::<String, _>("status").as_str(),
            "inactive" | "active" | "error"
        )
    {
        return Err("Integration is no longer awaiting OAuth authorization".to_string());
    }
    let host_url = normalize_gitlab_host_url(&row.get::<String, _>("host_url"))
        .map_err(|_| "GitLab host must use HTTPS".to_string())?;

    let creds = load_decrypted_credentials(
        pool,
        encryption_key,
        integration_id,
        &["oauth_client_id", "oauth_client_secret"],
    )
    .await
    .map_err(|e| format!("Failed to load OAuth credentials: {e}"))?;
    let client_id = creds
        .get("oauth_client_id")
        .ok_or_else(|| "OAuth client_id not found".to_string())?;
    let client_secret = creds
        .get("oauth_client_secret")
        .ok_or_else(|| "OAuth client_secret not found".to_string())?;

    let http_client =
        super::scm_http_client().map_err(|e| format!("failed to build HTTP client: {e}"))?;
    let tokens = post_oauth_token(
        http_client,
        &host_url,
        &[
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("code", code),
            ("redirect_uri", callback_url),
            ("grant_type", "authorization_code"),
        ],
    )
    .await
    .map_err(|e| format!("GitLab token exchange failed: {e}"))?;

    let user_resp = http_client
        .get(format!("{host_url}/api/v4/user"))
        .header("Authorization", format!("Bearer {}", tokens.access_token))
        .header("User-Agent", "oore-ci")
        .send()
        .await
        .map_err(|e| format!("Failed to fetch GitLab user: {e}"))?;

    let user: GitLabUser = user_resp
        .error_for_status()
        .map_err(|e| format!("Failed to fetch GitLab user: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Failed to read GitLab user: {e}"))?;
    let renamed_installation = check_oauth_account(
        pool,
        http_client,
        &host_url,
        &tokens.access_token,
        integration_id,
        &user,
    )
    .await?;
    let username = user.username;
    let display_name = user.name.unwrap_or_else(|| username.clone());

    // Integration stays `inactive` until ALL writes succeed.
    let now = now_unix();
    let encrypted_access_token = crypto::encrypt(&tokens.access_token, encryption_key)
        .map_err(|e| format!("Failed to encrypt access_token: {e}"))?;
    let refresh_token = tokens
        .refresh_token
        .as_deref()
        .ok_or_else(|| "GitLab OAuth response omitted refresh_token".to_string())?;
    let encrypted_refresh = crypto::encrypt(refresh_token, encryption_key)
        .map_err(|e| format!("Failed to encrypt refresh_token: {e}"))?;
    let expires_at = tokens.expires_in.map(|seconds| now + seconds);

    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| format!("Failed to start OAuth credential transaction: {e}"))?;
    upsert_credential(
        &mut *tx,
        integration_id,
        "access_token",
        &encrypted_access_token,
        expires_at,
        now,
    )
    .await
    .map_err(|e| format!("Failed to store access_token: {e}"))?;
    upsert_credential(
        &mut *tx,
        integration_id,
        "refresh_token",
        &encrypted_refresh,
        None,
        now,
    )
    .await
    .map_err(|e| format!("Failed to store refresh_token: {e}"))?;

    // The upsert below then finds the row, and the apps linked to its
    // repositories stay linked.
    if let Some(installation_id) = renamed_installation {
        sqlx::query(
            "UPDATE integration_installations SET external_id = ?1, account_name = ?1 WHERE id = ?2",
        )
        .bind(&username)
        .bind(&installation_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Failed to save the source's account: {e}"))?;
    }
    let inst_id: String = sqlx::query_scalar(
        "INSERT INTO integration_installations (id, integration_id, external_id, account_name, account_type, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, 'user', ?5, ?5) \
         ON CONFLICT(integration_id, external_id) DO UPDATE SET \
         account_name = excluded.account_name, updated_at = excluded.updated_at RETURNING id",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(integration_id)
    .bind(&username)
    .bind(&username)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| format!("Failed to create installation: {e}"))?;

    sqlx::query("UPDATE integrations SET status = 'active', status_reason = NULL, updated_at = ?1 WHERE id = ?2")
        .bind(now)
        .bind(integration_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Failed to activate integration: {e}"))?;
    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit OAuth credential transaction: {e}"))?;

    if let Err(error) = record_credential_health(pool, integration_id, "oauth_app", "valid").await {
        error!(%error, integration_id, "failed to resolve GitLab OAuth credential incident");
    }
    clear_commit_status_refusals(pool, integration_id).await;

    // Best-effort finalization: sync projects and update display name.
    if let Err(e) = sync_gitlab_projects(
        http_client,
        pool,
        integration_id,
        &host_url,
        &inst_id,
        GitLabProjectSyncAuth {
            token: &tokens.access_token,
            mode: "oauth_app",
            encryption_key,
        },
        now,
    )
    .await
    {
        error!(error = ?e, "failed to sync GitLab projects after OAuth (non-fatal)");
    }

    let _ = sqlx::query("UPDATE integrations SET display_name = ?1, updated_at = ?2 WHERE id = ?3")
        .bind(format!("{display_name} ({host_url})"))
        .bind(now)
        .bind(integration_id)
        .execute(pool)
        .await;

    info!(integration_id = %integration_id, username = %username, "GitLab OAuth token exchange completed");
    Ok(())
}

#[cfg(test)]
mod sync_tests;
#[cfg(test)]
mod tests;
