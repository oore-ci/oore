//! Scoped download tokens for artifacts (OOR-140).
//!
//! Each token grants access to download a single artifact, with optional
//! single-use and time-limited expiry. Tokens are DB-backed (survive restarts).

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use oore_contract::{
    ArtifactDownloadTokenSummary, CreateScopedDownloadTokenRequest,
    CreateScopedDownloadTokenResponse, ListArtifactDownloadTokensResponse,
    RevokeArtifactDownloadTokenResponse,
};
use sqlx::{Row, SqlitePool};
use tracing::info;
use uuid::Uuid;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::{ProjectPermission, require_project_access};
use crate::token::{generate_token, hash_token};
use crate::util::{
    ApiFailure, ApiResult, api_err, bad_request, forbidden, log_internal_err, map_store_error,
    not_found, now_unix, unauthorized,
};

/// Default TTL for scoped download tokens: 24 hours.
const DEFAULT_TTL_SECS: i64 = 86_400;

/// Maximum TTL: 7 days.
const MAX_TTL_SECS: i64 = 604_800;

async fn require_project_artifact_write(
    pool: &SqlitePool,
    auth: &AuthUser,
    project_id: &str,
) -> Result<(), ApiFailure> {
    require_project_access(pool, &auth.0, project_id, ProjectPermission::WriteArtifacts).await?;
    Ok(())
}

async fn load_artifact_access(
    pool: &SqlitePool,
    artifact_id: &str,
) -> Result<(Option<i64>, String), ApiFailure> {
    let row = sqlx::query(
        "SELECT a.expires_at, b.project_id \
         FROM artifacts a \
         JOIN builds b ON b.id = a.build_id \
         WHERE a.id = ?1 AND a.state = 'available'",
    )
    .bind(artifact_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to fetch artifact"))?
    .ok_or_else(|| not_found("not_found", "Artifact not found"))?;

    Ok((row.get("expires_at"), row.get("project_id")))
}

/// A download token for `purpose`: `share_link`, `install_page` or
/// `latest_link`, which decides how an install through it is recorded.
pub async fn create_download_token(
    pool: &SqlitePool,
    artifact_id: &str,
    created_by: &str,
    ttl_secs: i64,
    single_use: bool,
    purpose: &str,
) -> Result<(String, String, String, i64), sqlx::Error> {
    let id = Uuid::new_v4().to_string();
    let token = generate_token();
    let hashed = hash_token(&token);
    let prefix = token[..8].to_string();
    let now = now_unix();
    let expires_at = now + ttl_secs;

    sqlx::query(
        "INSERT INTO artifact_download_tokens \
         (id, artifact_id, token_hash, prefix, created_by, expires_at, single_use, created_at, purpose) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )
    .bind(&id)
    .bind(artifact_id)
    .bind(&hashed)
    .bind(&prefix)
    .bind(created_by)
    .bind(expires_at)
    .bind(single_use as i32)
    .bind(now)
    .bind(purpose)
    .execute(pool)
    .await?;

    Ok((id, token, prefix, expires_at))
}

/// Validated token data needed to serve the download.
pub struct ValidatedDownloadToken {
    pub token_hash: String,
    pub artifact_id: String,
    pub artifact_type: String,
    pub file_path: String,
    pub artifact_name: String,
    pub single_use: bool,
    pub created_by: String,
    pub purpose: String,
    pub expires_at: i64,
    pub artifact_expires_at: Option<i64>,
}

pub async fn validate_download_token(
    pool: &SqlitePool,
    raw_token: &str,
) -> Result<Option<ValidatedDownloadToken>, sqlx::Error> {
    let hashed = hash_token(raw_token);
    let now = now_unix();

    let row = sqlx::query(
        "SELECT t.token_hash, t.artifact_id, t.single_use, t.created_by, t.purpose, t.expires_at, \
                a.artifact_type, a.file_path, a.name AS artifact_name, a.expires_at AS artifact_expires_at \
         FROM artifact_download_tokens t \
         JOIN artifacts a ON a.id = t.artifact_id \
         WHERE t.token_hash = ?1 \
           AND a.state = 'available' \
           AND t.revoked_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM artifact_download_tokens share \
                           WHERE share.token_hash = t.made_from AND share.revoked_at IS NOT NULL) \
           AND t.expires_at > ?2 \
           AND (t.single_use = 0 OR t.used_at IS NULL)",
    )
    .bind(&hashed)
    .bind(now)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|r| ValidatedDownloadToken {
        token_hash: r.get("token_hash"),
        artifact_id: r.get("artifact_id"),
        artifact_type: r.get("artifact_type"),
        file_path: r.get("file_path"),
        artifact_name: r.get("artifact_name"),
        single_use: r.get::<i32, _>("single_use") != 0,
        created_by: r.get("created_by"),
        purpose: r.get("purpose"),
        expires_at: r.get("expires_at"),
        artifact_expires_at: r.get("artifact_expires_at"),
    }))
}

/// Atomically claim a single-use token.  Returns `true` if this call won the
/// race (i.e. `used_at` was `NULL` and is now set).  A concurrent second call
/// will see `rows_affected == 0` and return `false`.
pub async fn claim_single_use_token(
    pool: &SqlitePool,
    token_hash: &str,
) -> Result<bool, ApiFailure> {
    let now = now_unix();
    let result = sqlx::query(
        "UPDATE artifact_download_tokens SET used_at = ?1 \
         WHERE token_hash = ?2 AND used_at IS NULL",
    )
    .bind(now)
    .bind(token_hash)
    .execute(pool)
    .await
    .map_err(log_internal_err(
        "db_error",
        "Failed to mark the download link as used",
    ))?;
    Ok(result.rows_affected() > 0)
}

/// `POST /v1/artifacts/{artifact_id}/scoped-token` — create a scoped download token.
pub async fn create_scoped_token_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(artifact_id): Path<String>,
    Json(req): Json<CreateScopedDownloadTokenRequest>,
) -> ApiResult<CreateScopedDownloadTokenResponse> {
    let ttl = req.ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
    if ttl < 60 {
        return Err(bad_request(
            "validation_error",
            "TTL must be at least 60 seconds",
        ));
    }
    if ttl > MAX_TTL_SECS {
        return Err(bad_request(
            "validation_error",
            "TTL must not exceed 604800 seconds (7 days)",
        ));
    }

    let pool = state.db.clone();

    let (artifact_expires_at, project_id) = load_artifact_access(&pool, &artifact_id).await?;
    require_project_artifact_write(&pool, &auth, &project_id).await?;
    crate::artifacts::refuse_expired(artifact_expires_at)?;

    let base = crate::testers::public_base(&pool).await?;
    let (id, token, prefix, expires_at) = create_download_token(
        &pool,
        &artifact_id,
        &auth.0.user_id,
        ttl,
        req.single_use,
        "share_link",
    )
    .await
    .map_err(log_internal_err(
        "db_error",
        "Failed to create download token",
    ))?;

    let download_url = format!("{base}/install/artifact/{token}");

    let details = serde_json::json!({
        "artifact_id": artifact_id,
        "token_prefix": prefix,
        "single_use": req.single_use,
        "ttl_secs": ttl,
        "expires_at": expires_at,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "scoped_download_token_created",
        "artifact_download_token",
        Some(&id),
        Some(&details),
    )
    .await;

    info!(
        user_id = %auth.0.user_id,
        artifact_id = %artifact_id,
        token_id = %id,
        single_use = req.single_use,
        "scoped download token created"
    );

    Ok(Json(CreateScopedDownloadTokenResponse {
        id,
        download_url,
        token,
        prefix,
        expires_at,
        single_use: req.single_use,
    }))
}

/// `GET /v1/artifacts/{artifact_id}/scoped-tokens` — list scoped tokens for an artifact.
pub async fn list_scoped_tokens_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(artifact_id): Path<String>,
) -> ApiResult<ListArtifactDownloadTokensResponse> {
    let pool = state.db.clone();
    let (_, project_id) = load_artifact_access(&pool, &artifact_id).await?;
    require_project_artifact_write(&pool, &auth, &project_id).await?;
    let now = now_unix();

    let rows = sqlx::query(
        "SELECT t.id, t.artifact_id, t.prefix, t.created_by, t.expires_at, \
                t.single_use, t.used_at, t.revoked_at, t.created_at, \
                u.email AS created_by_email \
         FROM artifact_download_tokens t \
         JOIN users u ON u.id = t.created_by \
         WHERE t.artifact_id = ?1 \
         ORDER BY t.created_at DESC",
    )
    .bind(&artifact_id)
    .fetch_all(&pool)
    .await
    .map_err(log_internal_err(
        "db_error",
        "Failed to list download tokens",
    ))?;

    let tokens: Vec<ArtifactDownloadTokenSummary> = rows
        .iter()
        .map(|r| {
            let expires_at: i64 = r.get("expires_at");
            let used_at: Option<i64> = r.get("used_at");
            let revoked_at: Option<i64> = r.get("revoked_at");
            let single_use = r.get::<i32, _>("single_use") != 0;

            ArtifactDownloadTokenSummary {
                id: r.get("id"),
                artifact_id: r.get("artifact_id"),
                prefix: r.get("prefix"),
                created_by: r.get("created_by"),
                created_by_email: r.get("created_by_email"),
                expires_at,
                single_use,
                used_at,
                revoked_at,
                is_expired: expires_at <= now,
                is_used: single_use && used_at.is_some(),
                is_revoked: revoked_at.is_some(),
                created_at: r.get("created_at"),
            }
        })
        .collect();

    Ok(Json(ListArtifactDownloadTokensResponse { tokens }))
}

/// `DELETE /v1/artifact-tokens/{token_id}` — revoke a scoped download token.
pub async fn revoke_scoped_token_handler(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(token_id): Path<String>,
) -> ApiResult<RevokeArtifactDownloadTokenResponse> {
    let pool = state.db.clone();

    let row = sqlx::query(
        "SELECT t.created_by, t.revoked_at, b.project_id \
         FROM artifact_download_tokens t \
         JOIN artifacts a ON a.id = t.artifact_id \
         JOIN builds b ON b.id = a.build_id \
         WHERE t.id = ?1",
    )
    .bind(&token_id)
    .fetch_optional(&pool)
    .await
    .map_err(log_internal_err(
        "db_error",
        "Failed to query download token",
    ))?;

    let row = row.ok_or_else(|| not_found("not_found", "Download token not found"))?;

    let project_id: String = row.get("project_id");
    require_project_artifact_write(&pool, &auth, &project_id).await?;

    let revoked_at: Option<i64> = row.get("revoked_at");
    if revoked_at.is_some() {
        return Ok(Json(RevokeArtifactDownloadTokenResponse { revoked: true }));
    }

    // Non-admin users can only revoke their own tokens
    let created_by: String = row.get("created_by");
    let is_admin = auth.0.role == "owner" || auth.0.role == "admin";
    if !is_admin && created_by != auth.0.user_id {
        return Err(forbidden(
            "permission_denied",
            "You can only revoke your own download tokens",
        ));
    }

    let now = now_unix();
    // The install links opened from it end with it.
    sqlx::query(
        "UPDATE artifact_download_tokens SET revoked_at = ?1 \
         WHERE id = ?2 OR made_from = (SELECT token_hash FROM artifact_download_tokens WHERE id = ?2)",
    )
        .bind(now)
        .bind(&token_id)
        .execute(&pool)
        .await
        .map_err(log_internal_err(
            "db_error",
            "Failed to revoke download token",
        ))?;

    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "scoped_download_token_revoked",
        "artifact_download_token",
        Some(&token_id),
        None,
    )
    .await;

    info!(
        user_id = %auth.0.user_id,
        token_id = %token_id,
        "scoped download token revoked"
    );

    Ok(Json(RevokeArtifactDownloadTokenResponse { revoked: true }))
}

/// `GET /install/artifact/{token}` — download an artifact via scoped token (no session auth).
pub async fn download_via_scoped_token(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> Result<Response, ApiFailure> {
    let pool = state.db.clone();

    let validated = validate_download_token(&pool, &token)
        .await
        .map_err(log_internal_err(
            "db_error",
            "Failed to validate download token",
        ))?
        .ok_or_else(|| {
            unauthorized(
                "invalid_token",
                "Download token is invalid, expired, or already used",
            )
        })?;

    // Check if the artifact itself has expired
    crate::artifacts::refuse_expired(validated.artifact_expires_at)?;

    let network_settings =
        crate::instance_settings::load_effective_external_access_network_settings(&pool)
            .await
            .map_err(map_store_error("Failed to load artifact delivery settings"))?;
    let storage = state.storage.read().await.clone();
    let warpgate_ticket = if validated.artifact_type == "ipa" {
        crate::instance_settings::load_warpgate_install_ticket(&pool, &state.encryption_key)
            .await
            .map_err(log_internal_err(
                "warpgate_ticket_error",
                "Failed to load Warpgate install configuration",
            ))?
    } else {
        None
    };

    // S3/R2 returns a presigned object URL; local storage returns a second,
    // short-lived token URL on the artifact delivery origin.
    let download_url = storage
        .generate_download_url_with_base(
            &validated.file_path,
            900,
            network_settings
                .artifact_delivery_url
                .as_deref()
                .or(network_settings.public_url.as_deref()),
            warpgate_ticket
                .as_deref()
                .map(|ticket| ("warpgate-ticket", ticket)),
        )
        .await
        .map_err(log_internal_err(
            "storage_error",
            "Failed to generate download URL",
        ))?;

    let Some(url) = download_url else {
        return Err(api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_not_configured",
            "Artifact storage backend is not configured",
        ));
    };

    // Claimed last, so a failure above does not use up a one-time link.
    if validated.single_use && !claim_single_use_token(&pool, &validated.token_hash).await? {
        return Err(unauthorized(
            "invalid_token",
            "Download token is invalid, expired, or already used",
        ));
    }

    crate::testers::record_install(&pool, &validated).await;

    Ok(Redirect::temporary(&url).into_response())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::store::test_db::TestDaemon;

    /// The app `p1` with the files `apk` and `ipa`, the app `p2` with the
    /// file `other`, and people of every role. A person's id is their name.
    async fn daemon() -> TestDaemon {
        let (base, pool, dir) = crate::testers::tests::daemon_with_files().await;
        for statement in [
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             SELECT value, value || '@example.com', value, \
                CASE value WHEN 'owner' THEN 'owner' WHEN 'admin' THEN 'admin' \
                           WHEN 'tester' THEN 'qa_viewer' ELSE 'developer' END, 0, 0 \
             FROM json_each('[\"owner\",\"admin\",\"maintainer\",\"developer\",\"viewer\",\"tester\",\"outsider\"]')",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p2', 'Coin', 'owner', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl2', 'p2', 'Android', 0, 0)",
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
               queued_at, created_at, updated_at, notified_status) \
             VALUES ('b2', 'p2', 'pl2', 1, 'succeeded', 'manual', 0, 0, 0, 'succeeded')",
            "INSERT INTO artifacts (id, build_id, name, file_path, artifact_type, metadata, created_at) \
             VALUES ('other', 'b2', 'other', 'x/other', 'apk', '{}', 0)",
            "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
             VALUES ('m1', 'p1', 'maintainer', 'maintainer', 'owner', 0, 0), \
                    ('m2', 'p1', 'developer', 'developer', 'owner', 0, 0), \
                    ('m3', 'p1', 'viewer', 'viewer', 'owner', 0, 0), \
                    ('m4', 'p1', 'tester', 'maintainer', 'owner', 0, 0), \
                    ('m5', 'p2', 'outsider', 'maintainer', 'owner', 0, 0)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let files = dir.path().join("artifacts/x");
        std::fs::create_dir_all(&files).unwrap();
        for file in ["apk", "ipa", "other"] {
            std::fs::write(files.join(file), format!("bytes of {file}")).unwrap();
        }
        TestDaemon {
            base,
            pool,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            _dir: dir,
        }
    }

    async fn mint(d: &TestDaemon, session: &str, artifact: &str, body: Value) -> Value {
        let path = format!("/v1/artifacts/{artifact}/scoped-token");
        let (status, answer) = d.request("POST", Some(session), &path, Some(body)).await;
        assert_eq!(status, 200, "{answer}");
        answer
    }

    /// What someone without an account gets from a link: the file's content,
    /// or the status and code of the refusal.
    async fn open(d: &TestDaemon, link: &Value) -> Result<String, (u16, String)> {
        let here = |url: &str| url.replace("https://oore.example.com", &d.base);
        let link = here(link["download_url"].as_str().unwrap());
        let answer = d.client.get(link).send().await.unwrap();
        if answer.status() != 307 {
            let status = answer.status().as_u16();
            let error: Value = answer.json().await.unwrap();
            return Err((status, error["code"].as_str().unwrap().to_string()));
        }
        let file = here(answer.headers()["location"].to_str().unwrap());
        let file = d.client.get(file).send().await.unwrap();
        assert_eq!(file.status(), 200);
        Ok(file.text().await.unwrap())
    }

    fn refused(status: u16, code: &str) -> Result<String, (u16, String)> {
        Err((status, code.to_string()))
    }

    async fn revoke(d: &TestDaemon, session: &str, link: &Value) -> u16 {
        let path = format!("/v1/artifact-tokens/{}", link["id"].as_str().unwrap());
        d.request("DELETE", Some(session), &path, None).await.0
    }

    #[tokio::test]
    async fn a_share_link_opens_only_its_file_and_only_while_it_lasts() {
        let d = daemon().await;
        let owner = &d.session("owner").await;
        let dead = refused(401, "invalid_token");
        let apk = mint(&d, owner, "apk", json!({})).await;
        let other = mint(&d, owner, "other", json!({})).await;
        for _ in 0..2 {
            assert_eq!(open(&d, &apk).await.unwrap(), "bytes of apk");
        }
        assert_eq!(open(&d, &other).await.unwrap(), "bytes of other");

        let once = mint(&d, owner, "apk", json!({ "single_use": true })).await;
        assert_eq!(open(&d, &once).await.unwrap(), "bytes of apk");
        assert_eq!(open(&d, &once).await, dead);

        let short = mint(&d, owner, "apk", json!({ "ttl_secs": 60 })).await;
        assert!(short["expires_at"].as_i64().unwrap() <= now_unix() + 60);
        sqlx::query("UPDATE artifact_download_tokens SET expires_at = 1 WHERE id = ?1")
            .bind(short["id"].as_str().unwrap())
            .execute(&d.pool)
            .await
            .unwrap();
        assert_eq!(open(&d, &short).await, dead);

        assert_eq!(revoke(&d, owner, &apk).await, 200);
        assert_eq!(open(&d, &apk).await, dead);
        // The other link is still good, until its file expires.
        assert_eq!(open(&d, &other).await.unwrap(), "bytes of other");
        sqlx::query("UPDATE artifacts SET expires_at = 1 WHERE id = 'other'")
            .execute(&d.pool)
            .await
            .unwrap();
        assert_eq!(open(&d, &other).await, refused(410, "artifact_expired"));

        // No link outlives a week, and none is made to a file that is gone.
        for (artifact, body, expected) in [
            ("apk", json!({ "ttl_secs": 604_801 }), 400),
            ("apk", json!({ "ttl_secs": 59 }), 400),
            ("apk", json!({ "ttl_secs": -1 }), 400),
            ("other", json!({}), 410),
            ("nope", json!({}), 404),
        ] {
            let path = format!("/v1/artifacts/{artifact}/scoped-token");
            let (status, answer) = d.request("POST", Some(owner), &path, Some(body)).await;
            assert_eq!(status, expected, "{answer}");
        }
        mint(&d, owner, "apk", json!({ "ttl_secs": 604_800 })).await;
    }

    #[tokio::test]
    async fn of_two_openings_of_a_one_time_link_at_once_only_one_wins() {
        let d = daemon().await;
        let owner = &d.session("owner").await;
        let once = mint(&d, owner, "apk", json!({ "single_use": true })).await;
        let token = once["token"].as_str().unwrap();
        // Both looked before either used it.
        let mut claims = Vec::new();
        for link in [
            validate_download_token(&d.pool, token).await.unwrap(),
            validate_download_token(&d.pool, token).await.unwrap(),
        ] {
            let hash = link.unwrap().token_hash;
            claims.push(claim_single_use_token(&d.pool, &hash).await.unwrap());
        }
        assert_eq!(claims, [true, false]);
    }

    #[tokio::test]
    async fn only_people_who_may_write_an_apps_files_handle_its_share_links() {
        let d = daemon().await;
        let owner = &d.session("owner").await;
        let kept = mint(&d, owner, "apk", json!({})).await;
        let admin = d.session("admin").await;
        let mut callers = vec![];
        for (person, expected) in [
            ("admin", 200),
            ("maintainer", 200),
            ("developer", 200),
            ("viewer", 403),
            ("tester", 403),
            ("outsider", 404),
        ] {
            callers.push((person, d.session(person).await, expected));
        }
        for (name, project, ability, expected) in [
            ("a token of the app", "p1", "build", 200),
            ("a token that only reads", "p1", "read", 403),
            ("a token of the other app", "p2", "build", 404),
        ] {
            let body = json!({
                "name": name, "role": "admin", "abilities": [ability], "project_ids": [project],
            });
            let (status, created) = d
                .request("POST", Some(&admin), "/v1/api-tokens", Some(body))
                .await;
            assert_eq!(status, 200, "{created}");
            callers.push((name, created["token"].as_str().unwrap().into(), expected));
        }
        for (who, session, expected) in &callers {
            let (status, answer) = d.get(session, "/v1/artifacts/apk/scoped-tokens").await;
            assert_eq!(status, *expected, "{who} lists: {answer}");
            let path = "/v1/artifacts/apk/scoped-token";
            let (status, answer) = d
                .request("POST", Some(session), path, Some(json!({})))
                .await;
            assert_eq!(status, *expected, "{who} creates: {answer}");
            if status == 200 {
                assert_eq!(revoke(&d, session, &answer).await, 200, "{who} revokes");
            } else {
                assert_eq!(revoke(&d, session, &kept).await, *expected, "{who} revokes");
            }
        }
        // Members revoke their own links; admins revoke anyone's.
        for (who, session, _) in &callers[1..3] {
            assert_eq!(revoke(&d, session, &kept).await, 403, "{who}");
        }
        assert!(open(&d, &kept).await.is_ok());
        assert_eq!(revoke(&d, &admin, &kept).await, 200);
        assert!(open(&d, &kept).await.is_err());

        for (method, path) in [
            ("GET", "/v1/artifacts/apk/scoped-tokens"),
            ("DELETE", "/v1/artifact-tokens/nope"),
        ] {
            assert_eq!(d.request(method, None, path, None).await.0, 401);
        }
    }

    #[tokio::test]
    async fn the_list_of_share_links_tells_their_state_and_never_the_link() {
        let d = daemon().await;
        let owner = &d.session("owner").await;
        let developer = &d.session("developer").await;
        let fresh = mint(&d, developer, "apk", json!({})).await;
        let used = mint(&d, owner, "apk", json!({ "single_use": true })).await;
        let revoked = mint(&d, owner, "apk", json!({})).await;
        let expired = mint(&d, owner, "apk", json!({})).await;
        let elsewhere = mint(&d, owner, "ipa", json!({})).await;
        open(&d, &used).await.unwrap();
        assert_eq!(revoke(&d, owner, &revoked).await, 200);
        sqlx::query("UPDATE artifact_download_tokens SET expires_at = 1 WHERE id = ?1")
            .bind(expired["id"].as_str().unwrap())
            .execute(&d.pool)
            .await
            .unwrap();

        let (status, list) = d.get(owner, "/v1/artifacts/apk/scoped-tokens").await;
        assert_eq!(status, 200, "{list}");
        let listed = list["tokens"].as_array().unwrap();
        assert_eq!(listed.len(), 4, "{list}");
        for (link, by, state) in [
            (&fresh, "developer@example.com", [false, false, false]),
            (&used, "owner@example.com", [true, false, false]),
            (&revoked, "owner@example.com", [false, true, false]),
            (&expired, "owner@example.com", [false, false, true]),
        ] {
            let shown = listed
                .iter()
                .find(|shown| shown["id"] == link["id"])
                .unwrap();
            let shown_state = ["is_used", "is_revoked", "is_expired"].map(|key| &shown[key]);
            assert_eq!(shown_state, state.map(Value::Bool).each_ref(), "{shown}");
            assert_eq!(shown["created_by_email"], by);
        }

        // The link itself is shown once, to whoever made it.
        let audited: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT action, details FROM audit_logs WHERE resource_type = 'artifact_download_token'",
        )
        .fetch_all(&d.pool)
        .await
        .unwrap();
        let revocations = audited
            .iter()
            .filter(|(action, _)| action == "scoped_download_token_revoked");
        assert_eq!((audited.len(), revocations.count()), (6, 1));
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT token_hash || ' ' || prefix FROM artifact_download_tokens")
                .fetch_all(&d.pool)
                .await
                .unwrap();
        for link in [&fresh, &used, &revoked, &expired, &elsewhere] {
            let token = link["token"].as_str().unwrap();
            for text in [list.to_string(), format!("{audited:?}"), stored.join(" ")] {
                assert!(!text.contains(token));
            }
            assert!(!list.to_string().contains(&hash_token(token)));
        }
    }
}
