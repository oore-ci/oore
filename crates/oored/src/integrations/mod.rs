pub mod github;
pub mod gitlab;
pub mod local_git;
pub mod webhooks;

use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// One connection-pooled client for GitHub and GitLab API traffic.
/// Notification delivery deliberately uses its own per-destination clients so
/// its DNS validation remains part of the SSRF boundary.
static SCM_HTTP_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())
});

pub(crate) fn scm_http_client() -> Result<&'static reqwest::Client, &'static str> {
    match &*SCM_HTTP_CLIENT {
        Ok(client) => Ok(client),
        Err(error) => Err(error.as_str()),
    }
}

/// How long GitLab may be silent during a Git transfer. Git reports progress
/// or sends a keepalive every five seconds while the server packs, so this only
/// ends a transfer that is stuck.
const SCM_TRANSFER_SILENCE: Duration = Duration::from_secs(120);

/// For Git transfers, which take as long as the repository is big. The API
/// client's limit includes the body, so it would cut them. Callers set the
/// longest time for the whole transfer on the request.
static SCM_TRANSFER_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(SCM_TRANSFER_SILENCE)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())
});

pub(crate) fn scm_transfer_client() -> Result<&'static reqwest::Client, &'static str> {
    SCM_TRANSFER_CLIENT.as_ref().map_err(String::as_str)
}

const FAVICON_DATA_URI: &str = "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyMTQgMjE0IiByb2xlPSJpbWciIGFyaWEtbGFiZWxsZWRieT0idGl0bGUgZGVzY3JpcHRpb24iPgogIDx0aXRsZSBpZD0idGl0bGUiPk9vcmU8L3RpdGxlPgogIDxkZXNjIGlkPSJkZXNjcmlwdGlvbiI+VHdvIGNpcmNsZXM6IGFuIG9wZW4gcmluZyBmb3IgdGhlIHNvdXJjZSBhbmQgYSBzb2xpZCBkaXNjIGZvciB0aGUgYnVpbGQuPC9kZXNjPgogIDxzdHlsZT5jaXJjbGV7Y29sb3I6IzE3MTcxN31AbWVkaWEgKHByZWZlcnMtY29sb3Itc2NoZW1lOmRhcmspe2NpcmNsZXtjb2xvcjojZjJmMmYyfX08L3N0eWxlPgogIDxjaXJjbGUgY3g9IjUwIiBjeT0iMTA3IiByPSIzOCIgZmlsbD0ibm9uZSIgc3Ryb2tlPSJjdXJyZW50Q29sb3IiIHN0cm9rZS13aWR0aD0iMjQiIC8+PGNpcmNsZSBjeD0iMTY0IiBjeT0iMTA3IiByPSI1MCIgZmlsbD0iY3VycmVudENvbG9yIiAvPgo8L3N2Zz4K";

fn render_redirect_page(title: &str, extra_head: &str, extra_css: &str, body: &str) -> String {
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
{extra_head}  <link rel="icon" href="{favicon}">
  <link rel="apple-touch-icon" href="{favicon}">
  <meta name="theme-color" content="#2457c5">
  <title>{title}</title>
  <style>
    body {{
      font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
      display: flex; align-items: center; justify-content: center;
      min-height: 100vh; margin: 0; background: #0a0a0a; color: #fafafa;
    }}
    .container {{ text-align: center; }}
    .spinner {{
      width: 32px; height: 32px; border: 3px solid #333;
      border-top-color: #fafafa; border-radius: 50%;
      animation: spin 0.8s linear infinite; margin: 0 auto 16px;
    }}
    @keyframes spin {{ to {{ transform: rotate(360deg); }} }}
{extra_css}  </style>
</head>
<body>
{body}
</body>
</html>"##,
        favicon = FAVICON_DATA_URI,
    )
}

pub(crate) fn error_page(title: &str, message: &str) -> String {
    let title = html_escape(title);
    render_redirect_page(
        &title,
        "",
        "    .container { max-width: 400px; padding: 24px; }
    h1 { font-size: 1.25rem; margin-bottom: 8px; }
    p { color: #a1a1a1; font-size: 0.875rem; }
",
        &format!(
            r##"  <div class="container">
    <h1>{title}</h1>
    <p>{message}</p>
  </div>"##,
            message = html_escape(message),
        ),
    )
}

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use oore_contract::{
    Integration, IntegrationDetailResponse, IntegrationInstallation, IntegrationRepository,
    ListInstallationsResponse, ListIntegrationsResponse, ListRepositoriesResponse,
    ListSourceRepositoriesResponse, OkResponse, RuntimeMode, ScmProvider, SourceRepository,
    SyncInstallationsRequest, SyncInstallationsResponse,
};
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Row, Sqlite};
use tracing::{error, info, warn};

use crate::AppState;
use crate::crypto;
use crate::extractors::AuthUser;
use crate::rbac::check_permission;
use crate::token::hash_token;
use crate::util::{
    ApiFailure, ApiResult, bad_gateway, bad_request, conflict, forbidden, html_escape,
    log_internal_err, map_store_error, not_found, now_unix,
};

pub(crate) struct CommitSummary {
    pub title: String,
    pub author: String,
}

/// The commit a branch points at, with its subject line when the source
/// reports one.
#[derive(Debug, Clone)]
pub(crate) struct BranchHead {
    pub sha: String,
    pub title: Option<String>,
}

fn callback_state_hash(token: &str) -> String {
    hash_token(urlencoding::decode(token).as_deref().unwrap_or(token))
}

/// The email of a user who may still change integrations, for a callback that
/// arrives after the request that started it.
async fn current_integration_writer(
    state: &AppState,
    pool: &sqlx::SqlitePool,
    user_id: &str,
) -> Option<String> {
    let row = sqlx::query("SELECT email, role FROM users WHERE id = ?1 AND status = 'active'")
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .ok()??;
    let role: String = row.get("role");
    check_permission(&state.enforcer, &role, "integrations", "write")
        .await
        .ok()?;
    Some(row.get("email"))
}

fn seal_token<T: Serialize>(value: &T, key: &[u8]) -> Result<String, anyhow::Error> {
    let encrypted = crypto::encrypt(&serde_json::to_string(value)?, key)?;
    // base64 is not URL-safe — use percent-encoding
    Ok(urlencoding::encode(&encrypted).into_owned())
}

/// Decrypt and validate an expiring state token.
fn open_token<T: serde::de::DeserializeOwned>(
    token: &str,
    key: &[u8],
    max_age_secs: i64,
    created_at: impl FnOnce(&T) -> i64,
    expired_msg: &'static str,
) -> Result<T, String> {
    let decoded = urlencoding::decode(token).map_err(|e| format!("url decode: {e}"))?;
    let json = crypto::decrypt(&decoded, key).map_err(|e| format!("decrypt: {e}"))?;
    let state: T = serde_json::from_str(&json).map_err(|e| format!("parse: {e}"))?;
    if now_unix() - created_at(&state) > max_age_secs {
        return Err(expired_msg.into());
    }
    Ok(state)
}

/// GitHub and GitLab are for an Oore that others reach, and for one in a
/// container, which has no folder of the computer to build from.
pub(crate) async fn require_remote_mode(pool: &sqlx::SqlitePool) -> Result<(), ApiFailure> {
    if crate::util::in_container() {
        return Ok(());
    }
    let mode = crate::instance_settings::load_runtime_mode(pool)
        .await
        .map_err(map_store_error("Failed to determine runtime mode"))?;

    if mode != RuntimeMode::Remote {
        return Err(forbidden(
            "mode_restricted",
            "Remote mode is required for GitHub/GitLab integrations",
        ));
    }

    Ok(())
}

/// Validate that a redirect URL belongs to configured trusted frontend origins.
pub(crate) fn validate_redirect_origin(
    url: &str,
    allowed_origins: &[String],
) -> Result<(), ApiFailure> {
    let parsed = url::Url::parse(url)
        .map_err(|_| bad_request("invalid_redirect_url", "redirect_url is not a valid URL"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(bad_request(
            "invalid_redirect_url",
            "redirect_url must not contain credentials",
        ));
    }

    let matches_allowed = allowed_origins.iter().any(|candidate| {
        let Ok(candidate_url) = url::Url::parse(candidate) else {
            return false;
        };
        parsed.scheme() == candidate_url.scheme()
            && parsed.host_str() == candidate_url.host_str()
            && parsed.port_or_known_default() == candidate_url.port_or_known_default()
    });
    if !matches_allowed {
        return Err(bad_request(
            "invalid_redirect_url",
            "redirect_url must match a configured redirect origin",
        ));
    }
    Ok(())
}

pub(crate) async fn resolve_branch_commit(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    repository_id: &str,
    branch: &str,
) -> Result<String, ApiFailure> {
    resolve_branch_head(pool, encryption_key, repository_id, branch)
        .await
        .map(|head| head.sha)
}

async fn load_linked_repository(
    pool: &sqlx::SqlitePool,
    repository_id: &str,
) -> Result<sqlx::sqlite::SqliteRow, ApiFailure> {
    sqlx::query(
        "SELECT i.id AS integration_id, i.provider, i.host_url, i.auth_mode, \
                inst.external_id AS installation_external_id, r.external_id AS repository_external_id, \
                r.full_name, r.html_url \
         FROM integration_repositories r \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         JOIN integrations i ON i.id = inst.integration_id \
         WHERE r.id = ?1 AND i.status = 'active'",
    )
    .bind(repository_id)
    .fetch_optional(pool)
    .await
    .map_err(crate::util::map_store_error("Failed to load the linked repository"))?
    .ok_or_else(|| {
        conflict("source_unresolvable",
            "The linked source is unavailable; reconnect it before triggering a build",
        )
    })
}

/// The commit `branch` points at in the linked repository, with its subject.
/// Only a branch is found: a build starts from what this returns.
pub(crate) async fn resolve_branch_head(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    repository_id: &str,
    branch: &str,
) -> Result<BranchHead, ApiFailure> {
    resolve_head(pool, encryption_key, repository_id, branch, false).await
}

/// The commit a branch, a tag or a hash names, for looking at the
/// repository. Nothing is built from it.
pub(crate) async fn resolve_revision_commit(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    repository_id: &str,
    revision: &str,
) -> Result<String, ApiFailure> {
    resolve_head(pool, encryption_key, repository_id, revision, true)
        .await
        .map(|head| head.sha)
}

async fn resolve_head(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    repository_id: &str,
    branch: &str,
    any_revision: bool,
) -> Result<BranchHead, ApiFailure> {
    if !any_revision && !is_branch_name(branch) {
        return Err(bad_request(
            "invalid_ref",
            format!("'{branch}' is not the name of a branch"),
        ));
    }
    let row = load_linked_repository(pool, repository_id).await?;

    let provider: String = row.get("provider");
    let integration_id: String = row.get("integration_id");
    match provider.as_str() {
        "local_git" => {
            let path: Option<String> = row.get("html_url");
            local_git::resolve_branch_commit(
                path.as_deref().ok_or_else(|| {
                    conflict(
                        "source_unresolvable",
                        "The linked local repository path is missing",
                    )
                })?,
                branch,
            )
            .await
        }
        "github" => {
            let installation_id: String = row.get("installation_external_id");
            let full_name: String = row.get("full_name");
            github::resolve_branch_commit(
                pool,
                encryption_key,
                &integration_id,
                &installation_id,
                &full_name,
                branch,
                any_revision,
            )
            .await
        }
        "gitlab" => {
            let host_url: String = row.get("host_url");
            let auth_mode: String = row.get("auth_mode");
            let repository_external_id: String = row.get("repository_external_id");
            gitlab::resolve_branch_commit(
                pool,
                encryption_key,
                &integration_id,
                &host_url,
                &auth_mode,
                &repository_external_id,
                branch,
                any_revision,
            )
            .await
        }
        _ => Err(conflict(
            "unsupported_provider",
            "The linked source provider cannot resolve branch revisions",
        )),
    }
}

/// Whether `name` can be the name of a branch, by git's own rules
/// (`git check-ref-format`).
pub(crate) fn is_branch_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.ends_with(".lock")
        && !["..", "//", "@{", "/."]
            .iter()
            .any(|bad| name.contains(bad))
        && name != "@"
        && name != "HEAD"
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '\u{7f}')
        })
}

/// Refuses `commit` unless `branch` of the linked repository holds it.
pub(crate) async fn require_commit_on_branch(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    repository_id: &str,
    commit: &str,
    branch: &str,
) -> Result<(), ApiFailure> {
    let head = resolve_branch_head(pool, encryption_key, repository_id, branch).await?;
    if head.sha.eq_ignore_ascii_case(commit) {
        return Ok(());
    }
    // What the commit has and the branch lacks: nothing, when it is on it.
    let beyond = compare_commits(pool, encryption_key, repository_id, &head.sha, commit).await?;
    if beyond.is_empty() {
        return Ok(());
    }
    Err(bad_request(
        "invalid_ref",
        format!("Commit {commit} is not on branch '{branch}'. Name the branch that has it."),
    ))
}

pub(crate) async fn compare_commits(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    repository_id: &str,
    base: &str,
    head: &str,
) -> Result<Vec<CommitSummary>, ApiFailure> {
    let row = load_linked_repository(pool, repository_id).await?;

    let provider: String = row.get("provider");
    let integration_id: String = row.get("integration_id");
    match provider.as_str() {
        "local_git" => {
            let path: Option<String> = row.get("html_url");
            local_git::compare_commits(
                path.as_deref().ok_or_else(|| {
                    conflict(
                        "source_unresolvable",
                        "The linked local repository path is missing",
                    )
                })?,
                base,
                head,
            )
            .await
        }
        "github" => {
            github::compare_commits(
                pool,
                encryption_key,
                &integration_id,
                &row.get::<String, _>("installation_external_id"),
                &row.get::<String, _>("full_name"),
                base,
                head,
            )
            .await
        }
        "gitlab" => {
            gitlab::compare_commits(
                pool,
                encryption_key,
                &integration_id,
                (
                    &row.get::<String, _>("host_url"),
                    &row.get::<String, _>("auth_mode"),
                    &row.get::<String, _>("repository_external_id"),
                ),
                base,
                head,
            )
            .await
        }
        _ => Err(conflict(
            "unsupported_provider",
            "The linked source provider cannot compare revisions",
        )),
    }
}

/// Files changed from `base` to `head` in a linked repository, for trigger
/// path filters. Errors are logged and reported as an unknown change set,
/// which lets the build through rather than silently dropping it.
pub(crate) async fn changed_files(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    repository_id: &str,
    base: &str,
    head: &str,
) -> Option<Vec<String>> {
    let row = load_linked_repository(pool, repository_id).await.ok()?;

    let integration_id: String = row.get("integration_id");
    let result = match row.get::<String, _>("provider").as_str() {
        "github" => {
            github::changed_files(
                pool,
                encryption_key,
                &integration_id,
                &row.get::<String, _>("installation_external_id"),
                &row.get::<String, _>("full_name"),
                base,
                head,
            )
            .await
        }
        "gitlab" => {
            gitlab::changed_files(
                pool,
                encryption_key,
                &integration_id,
                (
                    &row.get::<String, _>("host_url"),
                    &row.get::<String, _>("auth_mode"),
                    &row.get::<String, _>("repository_external_id"),
                ),
                base,
                head,
            )
            .await
        }
        _ => Ok(None),
    };
    result
        .inspect_err(|error| {
            warn!(%error, repository_id, "failed to list changed files; path filters will not skip this build")
        })
        .ok()
        .flatten()
}

async fn require_integration(pool: &sqlx::SqlitePool, id: &str) -> Result<(), ApiFailure> {
    let exists: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM integrations WHERE id = ?1")
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(map_store_error("Failed to fetch integration"))?;

    if !exists {
        return Err(not_found("not_found", "Integration not found"));
    }
    Ok(())
}

pub fn row_to_integration(row: &sqlx::sqlite::SqliteRow) -> Integration {
    Integration {
        id: row.get("id"),
        provider: row.get("provider"),
        host_url: row.get("host_url"),
        auth_mode: row.get("auth_mode"),
        status: row.get("status"),
        status_reason: row.get("status_reason"),
        status_checked_at: row.get("status_checked_at"),
        display_name: row.get("display_name"),
        app_id: row.get("app_id"),
        app_slug: row.get("app_slug"),
        created_by: row.get("created_by"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

pub fn row_to_installation(row: &sqlx::sqlite::SqliteRow) -> IntegrationInstallation {
    IntegrationInstallation {
        id: row.get("id"),
        integration_id: row.get("integration_id"),
        external_id: row.get("external_id"),
        account_name: row.get("account_name"),
        account_type: row.get("account_type"),
        created_at: row.get("created_at"),
    }
}

pub fn row_to_repository(row: &sqlx::sqlite::SqliteRow) -> IntegrationRepository {
    IntegrationRepository {
        id: row.get("id"),
        installation_id: row.get("installation_id"),
        external_id: row.get("external_id"),
        full_name: row.get("full_name"),
        default_branch: row.get("default_branch"),
        is_private: row.get::<i32, _>("is_private") != 0,
        avatar_url: row.get("avatar_url"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

#[derive(Debug, Deserialize)]
pub struct ListIntegrationsQuery {
    pub provider: Option<String>,
    pub q: Option<String>,
    pub sort: Option<String>,
    pub direction: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct ListReposQuery {
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// `GET /v1/integrations` — list all integrations (paginated, filterable).
pub async fn list_integrations(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<ListIntegrationsQuery>,
) -> ApiResult<ListIntegrationsResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "read").await?;

    let pool = &state.db;

    let limit = params.limit.unwrap_or(20).clamp(1, 200);
    let offset = params.offset.unwrap_or(0).max(0);
    let search = params.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let order = match params.sort.as_deref() {
        Some("name") => "COALESCE(display_name, provider)",
        Some("provider") => "provider",
        Some("status") => "status",
        _ => "updated_at",
    };
    let direction = if params.direction.as_deref() == Some("asc") {
        "ASC"
    } else {
        "DESC"
    };

    let push_filters = |query: &mut QueryBuilder<Sqlite>| {
        if let Some(provider) = &params.provider {
            query.push(" AND provider = ").push_bind(provider);
        }
        if let Some(search) = search {
            query
            .push(" AND lower(COALESCE(display_name, '') || ' ' || provider || ' ' || host_url || ' ' || auth_mode || ' ' || status) LIKE ")
            .push_bind(crate::util::like_contains(&search.to_lowercase())).push(" ESCAPE '\\'");
        }
    };
    let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM integrations WHERE 1 = 1");
    push_filters(&mut count);
    let total: i64 = count
        .build_query_scalar()
        .fetch_one(pool)
        .await
        .map_err(map_store_error("Failed to list integrations"))?;
    let active_total: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM integrations WHERE status = 'active'")
            .fetch_one(pool)
            .await
            .map_err(map_store_error("Failed to list integrations"))?;

    let mut query = QueryBuilder::<Sqlite>::new("SELECT * FROM integrations WHERE 1 = 1");
    push_filters(&mut query);
    query
        .push(" ORDER BY ")
        .push(order)
        .push(" ")
        .push(direction)
        .push(", id ASC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    let rows = query
        .build()
        .fetch_all(pool)
        .await
        .map_err(map_store_error("Failed to list integrations"))?;

    let integrations = rows.iter().map(row_to_integration).collect();

    Ok(Json(ListIntegrationsResponse {
        integrations,
        total,
        active_total,
    }))
}

/// `GET /v1/integrations/{id}` — detail view with counts.
pub async fn get_integration(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<IntegrationDetailResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "read").await?;

    let pool = &state.db;

    let row = sqlx::query("SELECT * FROM integrations WHERE id = ?1")
        .bind(&id)
        .fetch_optional(pool)
        .await
        .map_err(map_store_error("Failed to fetch integration"))?
        .ok_or_else(|| not_found("not_found", "Integration not found"))?;

    let integration = row_to_integration(&row);

    let installation_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM integration_installations WHERE integration_id = ?1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .map_err(map_store_error("Failed to fetch integration"))?;

    let repository_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM integration_repositories r \
         JOIN integration_installations i ON i.id = r.installation_id \
         WHERE i.integration_id = ?1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .map_err(map_store_error("Failed to fetch integration"))?;

    let last_webhook_at: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(received_at) FROM integration_webhooks WHERE integration_id = ?1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .map_err(map_store_error("Failed to fetch integration"))?;

    Ok(Json(IntegrationDetailResponse {
        integration,
        installation_count,
        repository_count,
        last_webhook_at,
    }))
}

/// Cancels the unassigned builds of `repository_ids`, unlinks their apps and
/// deletes them, except those a running build still uses.
async fn cleanup_removed_repositories(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    repository_ids: &[String],
) -> Result<u64, sqlx::Error> {
    if repository_ids.is_empty() {
        return Ok(0);
    }
    cancel_unassigned_builds_for_removed_repositories(tx, repository_ids).await?;
    let ids_json = serde_json::json!(repository_ids).to_string();
    sqlx::query(
        "UPDATE projects SET repository_id = NULL \
         WHERE repository_id IN (SELECT value FROM json_each(?1))",
    )
    .bind(&ids_json)
    .execute(&mut **tx)
    .await?;

    let deleted = sqlx::query(
        "DELETE FROM integration_repositories \
         WHERE id IN (SELECT value FROM json_each(?1)) \
           AND NOT EXISTS (\
             SELECT 1 FROM builds b \
             WHERE b.status IN ('assigned', 'running') \
               AND json_extract(b.config_snapshot, '$.repository_id') = integration_repositories.id\
           )",
    )
    .bind(&ids_json)
    .execute(&mut **tx)
    .await?;
    Ok(deleted.rows_affected())
}

pub(crate) async fn delete_integration_records(
    pool: &sqlx::SqlitePool,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let repository_ids = sqlx::query_scalar::<_, String>(
        "SELECT r.id FROM integration_repositories r \
         JOIN integration_installations i ON i.id = r.installation_id \
         WHERE i.integration_id = ?1",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    cancel_unassigned_builds_for_removed_repositories(&mut tx, &repository_ids).await?;
    sqlx::query(
        "UPDATE projects SET repository_id = NULL \
         WHERE repository_id IN (\
             SELECT r.id FROM integration_repositories r \
             JOIN integration_installations i ON i.id = r.installation_id \
             WHERE i.integration_id = ?1\
         )",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    // Its webhooks go with it; the builds they started stay.
    sqlx::query(
        "UPDATE builds SET webhook_id = NULL WHERE webhook_id IN \
           (SELECT id FROM integration_webhooks WHERE integration_id = ?1)",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    // Nobody can repair a source that is gone.
    sqlx::query(
        "UPDATE operator_incidents SET status = 'resolved', resolved_at = ?1, updated_at = ?1 \
         WHERE resource_kind = 'source' AND resource_id = ?2 AND status = 'open'",
    )
    .bind(now_unix())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let deleted = sqlx::query("DELETE FROM integrations WHERE id = ?1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(deleted.rows_affected() > 0)
}

/// A source cannot go while a build that needs it is on a runner.
async fn refuse_with_active_builds(
    pool: &sqlx::SqlitePool,
    integration_id: &str,
) -> Result<(), ApiFailure> {
    let active_builds: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM builds b \
         JOIN integration_repositories r \
           ON r.id = json_extract(b.config_snapshot, '$.repository_id') \
         JOIN integration_installations i ON i.id = r.installation_id \
         WHERE i.integration_id = ?1 \
           AND b.status IN ('assigned', 'running')",
    )
    .bind(integration_id)
    .fetch_one(pool)
    .await
    .map_err(map_store_error(
        "Failed to check whether the source is in use",
    ))?;
    if active_builds > 0 {
        return Err(conflict(
            "integration_has_active_builds",
            "This source has assigned or running builds. Let them finish, then disconnect it.",
        ));
    }
    Ok(())
}

pub(crate) async fn cancel_unassigned_builds_for_removed_repositories(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    repository_ids: &[String],
) -> Result<(), sqlx::Error> {
    if repository_ids.is_empty() {
        return Ok(());
    }
    let repository_ids = serde_json::to_string(repository_ids).unwrap_or_else(|_| "[]".into());
    let now = crate::util::now_unix();
    sqlx::query(
        "INSERT INTO build_events \
         (id, build_id, from_status, to_status, actor, reason, created_at) \
         SELECT lower(hex(randomblob(16))), b.id, b.status, 'canceled', 'system', \
                'Canceled because the project source became unavailable; choose a source and trigger a new build', ?1 \
         FROM builds b \
         JOIN projects p ON p.id = b.project_id \
         WHERE p.repository_id IN (SELECT value FROM json_each(?2)) \
           AND b.status IN ('queued', 'scheduled')",
    )
    .bind(now)
    .bind(&repository_ids)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE builds \
         SET status = 'canceled', runner_id = NULL, signing_token_hash = NULL, \
             finished_at = ?1, updated_at = ?1 \
         WHERE status IN ('queued', 'scheduled') \
           AND project_id IN ( \
             SELECT id FROM projects \
             WHERE repository_id IN (SELECT value FROM json_each(?2)) \
           )",
    )
    .bind(now)
    .bind(repository_ids)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// `DELETE /v1/integrations/{id}` — disconnect and cascade delete.
pub async fn delete_integration(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<OkResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "delete").await?;

    let pool = &state.db;

    let row = sqlx::query("SELECT provider, display_name FROM integrations WHERE id = ?1")
        .bind(&id)
        .fetch_optional(pool)
        .await
        .map_err(map_store_error("Failed to fetch integration"))?
        .ok_or_else(|| not_found("not_found", "Integration not found"))?;

    let provider: String = row.get("provider");
    let display_name: Option<String> = row.get("display_name");

    refuse_with_active_builds(pool, &id).await?;

    // Credentials, installations, repositories, and webhooks cascade from the integration.
    delete_integration_records(pool, &id)
        .await
        .map_err(map_store_error("Failed to delete integration"))?;
    github::forget_installation_tokens(&id);

    let details = serde_json::json!({
        "provider": provider,
        "display_name": display_name,
        "deleted_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "integration_deleted",
        "integration",
        Some(&id),
        Some(&details),
    )
    .await;

    info!(integration_id = %id, provider = %provider, "integration deleted");

    Ok(Json(OkResponse { ok: true }))
}

/// `GET /v1/integrations/{id}/repositories` — list repos for an integration.
pub async fn list_repositories(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
    Query(params): Query<ListReposQuery>,
) -> ApiResult<ListRepositoriesResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "read").await?;

    let pool = &state.db;

    require_integration(pool, &id).await?;

    let limit = params.limit.unwrap_or(20).clamp(1, 100);
    let offset = params.offset.unwrap_or(0).max(0);
    let search = params.q.as_deref().map(str::trim).filter(|q| !q.is_empty());

    let mut count = QueryBuilder::<Sqlite>::new(
        "SELECT COUNT(*) FROM integration_repositories r JOIN integration_installations i ON i.id = r.installation_id WHERE i.integration_id = ",
    );
    count.push_bind(&id);
    if let Some(search) = search {
        count
            .push(" AND lower(r.full_name || ' ' || COALESCE(r.default_branch, '') || ' ' || CASE WHEN r.is_private THEN 'private' ELSE 'public' END) LIKE ")
            .push_bind(crate::util::like_contains(&search.to_lowercase())).push(" ESCAPE '\\'");
    }
    let total: i64 = count
        .build_query_scalar()
        .fetch_one(pool)
        .await
        .map_err(map_store_error("Failed to list repositories"))?;

    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT r.* FROM integration_repositories r JOIN integration_installations i ON i.id = r.installation_id WHERE i.integration_id = ",
    );
    query.push_bind(&id);
    if let Some(search) = search {
        query
            .push(" AND lower(r.full_name || ' ' || COALESCE(r.default_branch, '') || ' ' || CASE WHEN r.is_private THEN 'private' ELSE 'public' END) LIKE ")
            .push_bind(crate::util::like_contains(&search.to_lowercase())).push(" ESCAPE '\\'");
    }
    query
        .push(" ORDER BY r.full_name ASC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    let rows = query
        .build()
        .fetch_all(pool)
        .await
        .map_err(map_store_error("Failed to list repositories"))?;

    let repositories = rows.iter().map(row_to_repository).collect();

    Ok(Json(ListRepositoriesResponse {
        repositories,
        total,
    }))
}

/// `GET /v1/integration-repositories` — search repositories across integrations.
pub async fn list_source_repositories(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<ListReposQuery>,
) -> ApiResult<ListSourceRepositoriesResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "read").await?;

    let pool = &state.db;
    let limit = params.limit.unwrap_or(100).clamp(1, 100);
    let offset = params.offset.unwrap_or(0).max(0);
    let search = params.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let search_sql = "lower(r.full_name || ' ' || COALESCE(r.default_branch, '') || ' ' || i.provider || ' ' || i.host_url)";

    let mut count = QueryBuilder::<Sqlite>::new(
        "SELECT COUNT(*) FROM integration_repositories r JOIN integration_installations x ON x.id = r.installation_id JOIN integrations i ON i.id = x.integration_id",
    );
    if let Some(search) = search {
        count
            .push(" WHERE ")
            .push(search_sql)
            .push(" LIKE ")
            .push_bind(crate::util::like_contains(&search.to_lowercase()))
            .push(" ESCAPE '\\'");
    }
    let total: i64 = count
        .build_query_scalar()
        .fetch_one(pool)
        .await
        .map_err(map_store_error("Failed to list repositories"))?;

    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT r.*, i.id AS source_integration_id, i.provider AS source_provider, i.host_url AS source_host_url FROM integration_repositories r JOIN integration_installations x ON x.id = r.installation_id JOIN integrations i ON i.id = x.integration_id",
    );
    if let Some(search) = search {
        query
            .push(" WHERE ")
            .push(search_sql)
            .push(" LIKE ")
            .push_bind(crate::util::like_contains(&search.to_lowercase()))
            .push(" ESCAPE '\\'");
    }
    query
        .push(" ORDER BY r.full_name ASC, r.id ASC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    let rows = query
        .build()
        .fetch_all(pool)
        .await
        .map_err(map_store_error("Failed to list repositories"))?;

    let repositories = rows
        .iter()
        .map(|row| {
            let provider = row
                .get::<String, _>("source_provider")
                .parse::<ScmProvider>()
                .map_err(crate::util::map_store_error("Failed to list repositories"))?;

            Ok(SourceRepository {
                repository: row_to_repository(row),
                integration_id: row.get("source_integration_id"),
                provider,
                host_url: row.get("source_host_url"),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Json(ListSourceRepositoriesResponse {
        repositories,
        total,
    }))
}

/// `GET /v1/integration-repositories/{id}/avatar` — proxy a private GitLab avatar.
pub async fn repository_avatar(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> Result<Response, ApiFailure> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "read").await?;

    let pool = state.db.clone();
    let row = sqlx::query(
        "SELECT i.id AS integration_id, i.host_url, i.auth_mode, r.external_id, r.avatar_url \
         FROM integration_repositories r \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         JOIN integrations i ON i.id = inst.integration_id \
         WHERE r.id = ?1 AND i.provider = 'gitlab' AND i.status = 'active'",
    )
    .bind(&id)
    .fetch_optional(&pool)
    .await
    .map_err(crate::util::map_store_error(
        "Failed to load the repository avatar",
    ))?
    .ok_or_else(|| not_found("not_found", "GitLab repository avatar not found"))?;

    let avatar_url: Option<String> = row.get("avatar_url");
    let avatar_url = avatar_url
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| not_found("not_found", "GitLab repository avatar not found"))?;
    let (content_type, body) = gitlab::fetch_repository_avatar(
        &pool,
        &state.encryption_key,
        row.get("integration_id"),
        row.get("host_url"),
        row.get("auth_mode"),
        row.get("external_id"),
        &avatar_url,
    )
    .await?;

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .body(Body::from(body))
        .map_err(log_internal_err(
            "response_error",
            "Failed to return the repository avatar",
        ))
}

/// `GET /v1/integrations/{id}/installations` — list installations for an integration.
pub async fn list_installations(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<ListInstallationsResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "read").await?;

    let pool = &state.db;

    require_integration(pool, &id).await?;

    let rows = sqlx::query(
        "SELECT * FROM integration_installations WHERE integration_id = ?1 ORDER BY created_at DESC",
    )
    .bind(&id)
    .fetch_all(pool)
    .await
    .map_err(map_store_error("Failed to list installations"))?;

    let installations = rows.iter().map(row_to_installation).collect();

    Ok(Json(ListInstallationsResponse { installations }))
}

/// `POST /v1/integrations/{id}/installations` — sync installations and repositories.
///
/// - **GitHub**: fetch GitHub App installations + repositories and upsert them.
/// - **GitLab**: refresh accessible projects for linked accounts and upsert them.
pub async fn sync_installations(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(_req): Json<SyncInstallationsRequest>,
) -> ApiResult<SyncInstallationsResponse> {
    check_permission(&state.enforcer, &auth.0.role, "integrations", "write").await?;

    let pool = state.db.clone();
    require_remote_mode(&pool).await?;

    let provider: Option<String> =
        sqlx::query_scalar("SELECT provider FROM integrations WHERE id = ?1")
            .bind(&id)
            .fetch_optional(&pool)
            .await
            .map_err(map_store_error("Failed to fetch integration"))?;

    let provider = provider.ok_or_else(|| not_found("not_found", "Integration not found"))?;

    let installations = match provider.as_str() {
        "github" => github::perform_sync(&pool, &state.encryption_key, &id)
            .await
            .map_err(|msg| {
                error!(error = %msg, "sync failed");
                bad_gateway("sync_failed", msg)
            })?,
        "gitlab" => gitlab::perform_sync_installations(&pool, &state.encryption_key, &id).await?,
        other => {
            return Err(bad_request(
                "invalid_provider",
                format!("Unsupported integration provider: {other}"),
            ));
        }
    };

    Ok(Json(SyncInstallationsResponse { installations }))
}

#[cfg(test)]
mod branch_name_tests {
    use super::is_branch_name;

    #[test]
    fn only_a_branch_name_names_a_branch() {
        for name in [
            "main",
            "release/1.2",
            "feature/a-b_c",
            "v1.0",
            "user@fix",
            "ünï",
        ] {
            assert!(is_branch_name(name), "{name}");
        }
        for name in [
            "",
            "-x",
            "--all",
            "main..x",
            "main...x",
            "main^",
            "main~1",
            "main@{1}",
            "main:path",
            "a b",
            "a\\b",
            "a//b",
            "/a",
            "a/",
            "a.",
            "a.lock",
            ".a",
            "a/.b",
            "@",
            "HEAD",
            "a\nb",
            "a*",
            "a?",
            "a[",
        ] {
            assert!(!is_branch_name(name), "{name}");
        }
    }
}
