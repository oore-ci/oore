use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Context;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use oore_contract::{
    CreateSecretRequest, ListSecretsResponse, MAX_SECRET_VALUE_BYTES, OkResponse,
    RotateSecretRequest, RunnerJobSecret, RunnerJobSecretsResponse, SecretResponse, SecretScope,
    SecretSummary, validate_secret_name,
};
use sqlx::{Row, SqlitePool};
use tracing::{error, info};
use uuid::Uuid;

use crate::AppState;
use crate::credentials::Stored;
use crate::crypto;
use crate::extractors::AuthUser;
use crate::project_rbac::{ProjectPermission, require_pipeline_project_permission};
use crate::rbac::check_permission;
use crate::runners::{RunnerAuth, require_active_job_signing_grant};
use crate::util::{
    ApiFailure, ApiResult, bad_request, conflict, internal_err, is_unique_violation, not_found,
    now_unix, store_error,
};

/// The scope a request addresses, resolved from its route.
#[derive(Debug, Clone)]
pub(crate) struct SecretTarget {
    pub scope: SecretScope,
    pub project_id: Option<String>,
    pub pipeline_id: Option<String>,
}

impl SecretTarget {
    pub(crate) fn instance() -> Self {
        Self {
            scope: SecretScope::Instance,
            project_id: None,
            pipeline_id: None,
        }
    }

    fn audit_resource(&self) -> (&'static str, Option<&str>) {
        match self.scope {
            SecretScope::Instance => ("instance", None),
            SecretScope::Project => ("project", self.project_id.as_deref()),
            SecretScope::Pipeline => ("pipeline", self.pipeline_id.as_deref()),
        }
    }
}

pub(crate) fn secret_exists(name: &str) -> ApiFailure {
    conflict(
        "secret_exists",
        format!("Secret '{name}' already exists there; change its value instead"),
    )
}

pub(crate) fn parse_scope(raw: &str) -> SecretScope {
    match raw {
        "project" => SecretScope::Project,
        "pipeline" => SecretScope::Pipeline,
        _ => SecretScope::Instance,
    }
}

fn row_to_summary(row: &sqlx::sqlite::SqliteRow) -> SecretSummary {
    SecretSummary {
        id: row.get("id"),
        name: row.get("name"),
        scope: parse_scope(row.get::<String, _>("scope").as_str()),
        project_id: row.get("project_id"),
        pipeline_id: row.get("pipeline_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn validate_value(value: &str) -> Result<(), ApiFailure> {
    if value.is_empty() {
        return Err(bad_request(
            "invalid_input",
            "Secret value must not be empty",
        ));
    }
    if value.len() > MAX_SECRET_VALUE_BYTES {
        return Err(bad_request(
            "invalid_input",
            format!("Secret value exceeds {MAX_SECRET_VALUE_BYTES} bytes"),
        ));
    }
    Ok(())
}

async fn find_summary(
    pool: &SqlitePool,
    target: &SecretTarget,
    name: &str,
) -> Result<Option<SecretSummary>, ApiFailure> {
    let row = sqlx::query(
        "SELECT id, name, scope, project_id, pipeline_id, created_at, updated_at \
         FROM secrets WHERE scope = ?1 AND project_id IS ?2 AND pipeline_id IS ?3 AND name = ?4",
    )
    .bind(target.scope.as_str())
    .bind(&target.project_id)
    .bind(&target.pipeline_id)
    .bind(name)
    .fetch_optional(pool)
    .await
    .map_err(|e| store_error("Failed to load secret", e))?;
    Ok(row.as_ref().map(row_to_summary))
}

async fn list_for_target(
    pool: &SqlitePool,
    target: &SecretTarget,
) -> ApiResult<ListSecretsResponse> {
    let rows = sqlx::query(
        "SELECT id, name, scope, project_id, pipeline_id, created_at, updated_at \
         FROM secrets WHERE scope = ?1 AND project_id IS ?2 AND pipeline_id IS ?3 \
         ORDER BY name ASC",
    )
    .bind(target.scope.as_str())
    .bind(&target.project_id)
    .bind(&target.pipeline_id)
    .fetch_all(pool)
    .await
    .map_err(|e| store_error("Failed to list secrets", e))?;
    Ok(Json(ListSecretsResponse {
        secrets: rows.iter().map(row_to_summary).collect(),
    }))
}

pub(crate) async fn audit(
    pool: &SqlitePool,
    auth: &AuthUser,
    action: &str,
    target: &SecretTarget,
    name: &str,
) {
    let (resource_type, resource_id) = target.audit_resource();
    let details = serde_json::json!({
        "name": name,
        "scope": target.scope.as_str(),
        "actor": &auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        action,
        resource_type,
        resource_id,
        Some(&details),
    )
    .await;
}

async fn create_for_target(
    state: &AppState,
    auth: &AuthUser,
    target: SecretTarget,
    req: CreateSecretRequest,
) -> Result<(StatusCode, Json<SecretResponse>), ApiFailure> {
    let name = req.name.trim().to_string();
    validate_secret_name(&name)
        .map_err(|error| bad_request("invalid_input", format!("Secret name {error}")))?;
    validate_value(&req.value)?;

    if find_summary(&state.db, &target, &name).await?.is_some() {
        return Err(secret_exists(&name));
    }

    let encrypted = crypto::encrypt_api(
        &req.value,
        &state.encryption_key,
        "Failed to encrypt secret",
    )?;
    insert_secret(&state.db, &target, &name, &encrypted, &auth.0.user_id).await?;

    audit(&state.db, auth, "secret_created", &target, &name).await;
    info!(name = %name, scope = target.scope.as_str(), actor = %auth.0.email, "created secret");

    let secret = find_summary(&state.db, &target, &name)
        .await?
        .ok_or_else(|| store_error("Failed to load secret", "secret vanished after insert"))?;
    Ok((StatusCode::CREATED, Json(SecretResponse { secret })))
}

async fn insert_secret(
    pool: &SqlitePool,
    target: &SecretTarget,
    name: &str,
    encrypted: &str,
    actor_id: &str,
) -> Result<(), ApiFailure> {
    let now = now_unix();
    sqlx::query(
        "INSERT INTO secrets (
            id, scope, project_id, pipeline_id, name, value_encrypted,
            created_by, updated_by, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?8)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(target.scope.as_str())
    .bind(&target.project_id)
    .bind(&target.pipeline_id)
    .bind(name)
    .bind(encrypted)
    .bind(actor_id)
    .bind(now)
    .execute(pool)
    .await
    .map_err(|e| {
        // A concurrent request created it after the caller's check.
        if is_unique_violation(&e) {
            secret_exists(name)
        } else {
            store_error("Failed to save secret", e)
        }
    })?;
    Ok(())
}

async fn rotate_for_target(
    state: &AppState,
    auth: &AuthUser,
    target: SecretTarget,
    name: String,
    req: RotateSecretRequest,
) -> ApiResult<SecretResponse> {
    validate_value(&req.value)?;
    let encrypted = crypto::encrypt_api(
        &req.value,
        &state.encryption_key,
        "Failed to encrypt secret",
    )?;
    let result = sqlx::query(
        "UPDATE secrets SET value_encrypted = ?5, updated_by = ?6, updated_at = ?7 \
         WHERE scope = ?1 AND project_id IS ?2 AND pipeline_id IS ?3 AND name = ?4",
    )
    .bind(target.scope.as_str())
    .bind(&target.project_id)
    .bind(&target.pipeline_id)
    .bind(&name)
    .bind(encrypted)
    .bind(&auth.0.user_id)
    .bind(now_unix())
    .execute(&state.db)
    .await
    .map_err(|e| store_error("Failed to rotate secret", e))?;
    if result.rows_affected() == 0 {
        return Err(not_found("not_found", "Secret not found"));
    }

    audit(&state.db, auth, "secret_rotated", &target, &name).await;
    info!(name = %name, scope = target.scope.as_str(), actor = %auth.0.email, "rotated secret");
    // It may be the account a store is read with.
    crate::credentials::read_again(state, target.project_id.as_deref()).await;

    let secret = find_summary(&state.db, &target, &name)
        .await?
        .ok_or_else(|| not_found("not_found", "Secret not found"))?;
    Ok(Json(SecretResponse { secret }))
}

async fn delete_for_target(
    state: &AppState,
    auth: &AuthUser,
    target: SecretTarget,
    name: String,
) -> ApiResult<OkResponse> {
    let id: Option<String> = sqlx::query_scalar(
        "SELECT id FROM secrets \
         WHERE scope = ?1 AND project_id IS ?2 AND pipeline_id IS ?3 AND name = ?4",
    )
    .bind(target.scope.as_str())
    .bind(&target.project_id)
    .bind(&target.pipeline_id)
    .bind(&name)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| store_error("Failed to load secret", e))?;
    let id = id.ok_or_else(|| not_found("not_found", "Secret not found"))?;
    crate::credentials::release(state, auth, &Stored::Secret { id, name, target }).await
}

async fn project_target(
    state: &AppState,
    auth: &AuthUser,
    project_id: String,
    permission: ProjectPermission,
) -> Result<SecretTarget, ApiFailure> {
    crate::project_rbac::require_project_access(&state.db, &auth.0, &project_id, permission)
        .await?;
    crate::project_rbac::require_project_exists(&state.db, &project_id).await?;
    Ok(SecretTarget {
        scope: SecretScope::Project,
        project_id: Some(project_id),
        pipeline_id: None,
    })
}

async fn pipeline_target(
    state: &AppState,
    auth: &AuthUser,
    pipeline_id: String,
    permission: ProjectPermission,
) -> Result<SecretTarget, ApiFailure> {
    let project_id =
        require_pipeline_project_permission(&state.db, &auth.0, &pipeline_id, permission).await?;
    Ok(SecretTarget {
        scope: SecretScope::Pipeline,
        project_id: Some(project_id),
        pipeline_id: Some(pipeline_id),
    })
}

/// `GET /v1/secrets` — list instance secret names.
pub async fn list_instance_secrets(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<ListSecretsResponse> {
    check_permission(&state.enforcer, &auth.0.role, "instance_settings", "read").await?;
    list_for_target(&state.db, &SecretTarget::instance()).await
}

/// `POST /v1/secrets` — create an instance secret.
pub async fn create_instance_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<CreateSecretRequest>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiFailure> {
    check_permission(&state.enforcer, &auth.0.role, "instance_settings", "write").await?;
    create_for_target(&state, &auth, SecretTarget::instance(), req).await
}

/// `PUT /v1/secrets/{name}` — rotate an instance secret.
pub async fn rotate_instance_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(name): Path<String>,
    Json(req): Json<RotateSecretRequest>,
) -> ApiResult<SecretResponse> {
    check_permission(&state.enforcer, &auth.0.role, "instance_settings", "write").await?;
    rotate_for_target(&state, &auth, SecretTarget::instance(), name, req).await
}

/// `DELETE /v1/secrets/{name}` — delete an instance secret.
pub async fn delete_instance_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(name): Path<String>,
) -> ApiResult<OkResponse> {
    check_permission(&state.enforcer, &auth.0.role, "instance_settings", "write").await?;
    delete_for_target(&state, &auth, SecretTarget::instance(), name).await
}

/// `GET /v1/projects/{project_id}/secrets` — list project secret names.
pub async fn list_project_secrets(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<ListSecretsResponse> {
    let target = project_target(&state, &auth, project_id, ProjectPermission::Read).await?;
    list_for_target(&state.db, &target).await
}

/// `POST /v1/projects/{project_id}/secrets` — create a project secret.
pub async fn create_project_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Json(req): Json<CreateSecretRequest>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiFailure> {
    let target = project_target(
        &state,
        &auth,
        project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    create_for_target(&state, &auth, target, req).await
}

/// `PUT /v1/projects/{project_id}/secrets/{name}` — rotate a project secret.
pub async fn rotate_project_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((project_id, name)): Path<(String, String)>,
    Json(req): Json<RotateSecretRequest>,
) -> ApiResult<SecretResponse> {
    let target = project_target(
        &state,
        &auth,
        project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    rotate_for_target(&state, &auth, target, name, req).await
}

/// `DELETE /v1/projects/{project_id}/secrets/{name}` — delete a project secret.
pub async fn delete_project_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((project_id, name)): Path<(String, String)>,
) -> ApiResult<OkResponse> {
    let target = project_target(
        &state,
        &auth,
        project_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    delete_for_target(&state, &auth, target, name).await
}

/// `GET /v1/pipelines/{pipeline_id}/secrets` — list pipeline secret names.
pub async fn list_pipeline_secrets(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(pipeline_id): Path<String>,
) -> ApiResult<ListSecretsResponse> {
    let target = pipeline_target(&state, &auth, pipeline_id, ProjectPermission::Read).await?;
    list_for_target(&state.db, &target).await
}

/// `POST /v1/pipelines/{pipeline_id}/secrets` — create a pipeline secret.
pub async fn create_pipeline_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(pipeline_id): Path<String>,
    Json(req): Json<CreateSecretRequest>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiFailure> {
    let target = pipeline_target(
        &state,
        &auth,
        pipeline_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    create_for_target(&state, &auth, target, req).await
}

/// `PUT /v1/pipelines/{pipeline_id}/secrets/{name}` — rotate a pipeline secret.
pub async fn rotate_pipeline_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((pipeline_id, name)): Path<(String, String)>,
    Json(req): Json<RotateSecretRequest>,
) -> ApiResult<SecretResponse> {
    let target = pipeline_target(
        &state,
        &auth,
        pipeline_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    rotate_for_target(&state, &auth, target, name, req).await
}

/// `DELETE /v1/pipelines/{pipeline_id}/secrets/{name}` — delete a pipeline secret.
pub async fn delete_pipeline_secret(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((pipeline_id, name)): Path<(String, String)>,
) -> ApiResult<OkResponse> {
    let target = pipeline_target(
        &state,
        &auth,
        pipeline_id,
        ProjectPermission::ManagePipelines,
    )
    .await?;
    delete_for_target(&state, &auth, target, name).await
}

fn scope_rank(scope: SecretScope) -> u8 {
    match scope {
        SecretScope::Instance => 0,
        SecretScope::Project => 1,
        SecretScope::Pipeline => 2,
    }
}

/// The row that wins for each name visible to a pipeline, still encrypted.
/// On a name clash the pipeline scope wins over the project scope, which
/// wins over the instance scope.
async fn visible_secret_rows(
    pool: &SqlitePool,
    project_id: &str,
    pipeline_id: Option<&str>,
    name: Option<&str>,
) -> anyhow::Result<BTreeMap<String, (SecretScope, String)>> {
    let rows = sqlx::query(
        "SELECT name, scope, value_encrypted FROM secrets \
         WHERE (scope = 'instance' \
            OR (scope = 'project' AND project_id = ?1) \
            OR (scope = 'pipeline' AND pipeline_id IS ?2 AND ?2 IS NOT NULL)) \
           AND (?3 IS NULL OR name = ?3 OR id = ?3)",
    )
    .bind(project_id)
    .bind(pipeline_id)
    .bind(name)
    .fetch_all(pool)
    .await?;

    let mut visible: BTreeMap<String, (SecretScope, String)> = BTreeMap::new();
    for row in rows {
        let name: String = row.get("name");
        let scope = parse_scope(row.get::<String, _>("scope").as_str());
        if visible
            .get(&name)
            .is_some_and(|(existing, _)| scope_rank(*existing) >= scope_rank(scope))
        {
            continue;
        }
        visible.insert(name, (scope, row.get("value_encrypted")));
    }
    Ok(visible)
}

fn decrypt_visible(
    name: String,
    scope: SecretScope,
    encrypted: &str,
    encryption_key: &[u8],
) -> anyhow::Result<RunnerJobSecret> {
    let value = crypto::decrypt(encrypted, encryption_key)
        .with_context(|| format!("failed to decrypt the {} secret {name}", scope.as_str()))?;
    Ok(RunnerJobSecret { name, value, scope })
}

/// Decrypt every secret visible to a pipeline. Shadowed rows are never
/// decrypted, and an error names the secret that failed.
pub async fn resolve_secrets(
    pool: &SqlitePool,
    encryption_key: &[u8],
    project_id: &str,
    pipeline_id: Option<&str>,
) -> anyhow::Result<Vec<RunnerJobSecret>> {
    visible_secret_rows(pool, project_id, pipeline_id, None)
        .await?
        .into_iter()
        .map(|(name, (scope, encrypted))| decrypt_visible(name, scope, &encrypted, encryption_key))
        .collect()
}

/// Decrypt one secret by name for daemon-side store calls, using the same
/// precedence as job delivery.
pub async fn resolve_secret_value(
    pool: &SqlitePool,
    encryption_key: &[u8],
    project_id: &str,
    pipeline_id: Option<&str>,
    name: &str,
) -> anyhow::Result<Option<String>> {
    visible_secret_rows(pool, project_id, pipeline_id, Some(name))
        .await?
        .pop_first()
        .map(|(name, (scope, encrypted))| {
            decrypt_visible(name, scope, &encrypted, encryption_key).map(|secret| secret.value)
        })
        .transpose()
}

/// The row a pipeline resolves `name` to and when it last changed, so a
/// result recorded against a key can tell when the key behind the name is a
/// different one.
pub async fn visible_secret_version(
    pool: &SqlitePool,
    project_id: &str,
    pipeline_id: Option<&str>,
    name: &str,
) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT id || ':' || updated_at FROM secrets \
         WHERE (name = ?3 OR id = ?3) \
           AND (scope = 'instance' \
            OR (scope = 'project' AND project_id = ?1) \
            OR (scope = 'pipeline' AND pipeline_id IS ?2 AND ?2 IS NOT NULL)) \
         ORDER BY CASE scope WHEN 'pipeline' THEN 0 WHEN 'project' THEN 1 ELSE 2 END \
         LIMIT 1",
    )
    .bind(project_id)
    .bind(pipeline_id)
    .bind(name)
    .fetch_optional(pool)
    .await?)
}

/// The id of the secret a name means in an app, when there is one. An id
/// means itself while the app can see that secret.
pub(crate) async fn visible_secret_id(
    pool: &SqlitePool,
    project_id: &str,
    reference: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT id FROM secrets WHERE (name = ?2 OR id = ?2) \
           AND (scope = 'instance' OR (scope = 'project' AND project_id = ?1)) \
         ORDER BY CASE scope WHEN 'project' THEN 0 ELSE 1 END LIMIT 1",
    )
    .bind(project_id)
    .bind(reference)
    .fetch_optional(pool)
    .await
}

/// The name people know a secret by, for a reference that may be its id.
pub(crate) async fn secret_name(pool: &SqlitePool, reference: &str) -> sqlx::Result<String> {
    Ok(sqlx::query_scalar("SELECT name FROM secrets WHERE id = ?1")
        .bind(reference)
        .fetch_optional(pool)
        .await?
        .unwrap_or_else(|| reference.to_string()))
}

/// What a runner calls the app's Google Play account when the account's own
/// name means another secret in the build.
const APP_PLAY_ACCOUNT: &str = "OORE_GOOGLE_PLAY_ACCOUNT";

/// The name a runner finds `reference` under among the build's secrets.
pub(crate) async fn runner_secret_name(
    pool: &SqlitePool,
    project_id: &str,
    pipeline_id: &str,
    reference: &str,
) -> anyhow::Result<String> {
    let name = secret_name(pool, reference).await?;
    if name == reference {
        return Ok(name);
    }
    let named = visible_secret_version(pool, project_id, Some(pipeline_id), &name).await?;
    let exact = visible_secret_version(pool, project_id, Some(pipeline_id), reference).await?;
    Ok(if named == exact {
        name
    } else {
        APP_PLAY_ACCOUNT.to_string()
    })
}

/// Whether a secret named `name` is visible to a pipeline, without
/// decrypting anything.
pub async fn secret_name_visible(
    pool: &SqlitePool,
    project_id: &str,
    pipeline_id: Option<&str>,
    name: &str,
) -> anyhow::Result<bool> {
    Ok(visible_secret_version(pool, project_id, pipeline_id, name)
        .await?
        .is_some())
}

/// Every secret a build sees, and the app's Google Play account under a name
/// of its own when another secret has taken its name.
async fn job_secrets(
    state: &AppState,
    project_id: &str,
    pipeline_id: &str,
) -> anyhow::Result<Vec<RunnerJobSecret>> {
    let (pool, key) = (&state.db, &state.encryption_key);
    let mut secrets = resolve_secrets(pool, key, project_id, Some(pipeline_id)).await?;
    let connection =
        crate::store_connections::pipeline_google_play_connection(pool, pipeline_id).await?;
    if let Some(connection) = connection {
        let reference = &connection.service_account_secret;
        if runner_secret_name(pool, project_id, pipeline_id, reference).await? == APP_PLAY_ACCOUNT
            && let Some(value) =
                resolve_secret_value(pool, key, project_id, Some(pipeline_id), reference).await?
        {
            secrets.push(RunnerJobSecret {
                name: APP_PLAY_ACCOUNT.to_string(),
                value,
                scope: SecretScope::Project,
            });
        }
    }
    Ok(secrets)
}

/// `GET /v1/runners/{runner_id}/jobs/{job_id}/secrets` — deliver resolved
/// secrets to the runner assigned to an active job.
pub async fn get_job_secrets(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id)): Path<(String, String)>,
    runner_auth: RunnerAuth,
    headers: HeaderMap,
) -> ApiResult<RunnerJobSecretsResponse> {
    runner_auth.require(&runner_id)?;
    let pipeline_id =
        require_active_job_signing_grant(&state.db, &job_id, &runner_id, &headers).await?;
    let project_id: String = sqlx::query_scalar("SELECT project_id FROM pipelines WHERE id = ?1")
        .bind(&pipeline_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| store_error("Failed to load build secrets", e))?
        .ok_or_else(|| not_found("not_found", "Pipeline not found"))?;

    let secrets = job_secrets(&state, &project_id, &pipeline_id)
        .await
        .map_err(|e| {
            error!(error = %e, job_id = %job_id, "failed to resolve job secrets");
            internal_err(
                "decryption_error",
                format!("Failed to load build secrets: {e:#}"),
            )
        })?;
    Ok(Json(RunnerJobSecretsResponse { secrets }))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'owner@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'App', 'u1', 0, 0), ('p2', 'Other', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'Android', 0, 0), ('pl2', 'p1', 'Beta', 0, 0), \
             ('pl3', 'p2', 'Other app', 0, 0)",
        ])
        .await
    }

    async fn insert(
        pool: &SqlitePool,
        key: &[u8],
        scope: &str,
        project: Option<&str>,
        pipeline: Option<&str>,
        name: &str,
        value: &str,
    ) {
        sqlx::query(
            "INSERT INTO secrets (id, scope, project_id, pipeline_id, name, value_encrypted, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(scope)
        .bind(project)
        .bind(pipeline)
        .bind(name)
        .bind(crypto::encrypt(value, key).unwrap())
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn narrower_scope_wins_and_other_scopes_stay_hidden() {
        let pool = pool().await;
        let key = vec![7u8; 32];
        insert(&pool, &key, "instance", None, None, "TOKEN", "instance").await;
        insert(&pool, &key, "instance", None, None, "SHARED", "shared").await;
        insert(&pool, &key, "project", Some("p1"), None, "TOKEN", "project").await;
        insert(
            &pool,
            &key,
            "pipeline",
            Some("p1"),
            Some("pl1"),
            "TOKEN",
            "pipeline",
        )
        .await;
        insert(
            &pool,
            &key,
            "pipeline",
            Some("p1"),
            Some("pl2"),
            "OTHER",
            "other",
        )
        .await;
        insert(
            &pool,
            &key,
            "project",
            Some("p2"),
            None,
            "FOREIGN",
            "foreign",
        )
        .await;

        let secrets = resolve_secrets(&pool, &key, "p1", Some("pl1"))
            .await
            .unwrap();
        let pairs: Vec<(&str, &str)> = secrets
            .iter()
            .map(|secret| (secret.name.as_str(), secret.value.as_str()))
            .collect();
        assert_eq!(pairs, vec![("SHARED", "shared"), ("TOKEN", "pipeline")]);

        let project_only = resolve_secret_value(&pool, &key, "p1", None, "TOKEN")
            .await
            .unwrap();
        assert_eq!(project_only.as_deref(), Some("project"));
    }

    #[tokio::test]
    async fn an_app_uses_the_account_it_picked_not_one_of_the_same_name() {
        let pool = pool().await;
        let key = vec![7u8; 32];
        insert(&pool, &key, "instance", None, None, "PLAY", "shared").await;
        insert(&pool, &key, "project", Some("p1"), None, "PLAY", "own").await;
        let shared: String = sqlx::query_scalar("SELECT id FROM secrets WHERE scope = 'instance'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let value = |reference: String| {
            let (pool, key) = (pool.clone(), key.clone());
            async move {
                resolve_secret_value(&pool, &key, "p1", Some("pl1"), &reference)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(value("PLAY".into()).await.as_deref(), Some("own"));
        assert_eq!(value(shared.clone()).await.as_deref(), Some("shared"));

        // The app's own key takes the name in a build, so the account the app
        // picked reaches the runner under a name of its own.
        let runner = |project: &'static str, pipeline: &'static str| {
            let (pool, shared) = (pool.clone(), shared.clone());
            async move {
                runner_secret_name(&pool, project, pipeline, &shared)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(runner("p1", "pl1").await, APP_PLAY_ACCOUNT);
        assert_eq!(runner("p2", "pl3").await, "PLAY");
    }

    #[tokio::test]
    async fn a_lost_create_race_is_a_conflict() {
        let pool = pool().await;
        let target = SecretTarget {
            scope: SecretScope::Project,
            project_id: Some("p1".to_string()),
            pipeline_id: None,
        };
        insert(
            &pool,
            &[7u8; 32],
            "project",
            Some("p1"),
            None,
            "TOKEN",
            "first",
        )
        .await;

        let (status, Json(error)) = insert_secret(&pool, &target, "TOKEN", "second", "u1")
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error.code, "secret_exists");
    }

    fn target(scope: SecretScope, project: Option<&str>, pipeline: Option<&str>) -> SecretTarget {
        SecretTarget {
            scope,
            project_id: project.map(str::to_string),
            pipeline_id: pipeline.map(str::to_string),
        }
    }

    async fn publish_with(pool: &SqlitePool, pipeline: &str, secret: &str) {
        sqlx::query(
            "INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, created_at, updated_at) \
             VALUES (?1, ?1, 'google_play', 1, ?2, 0, 0)",
        )
        .bind(pipeline)
        .bind(
            serde_json::json!({ "enabled": true, "service_account_secret": secret, "track": "internal" })
                .to_string(),
        )
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn google_play_dependents_follow_secret_precedence() {
        let pool = pool().await;
        let key = vec![7u8; 32];
        for pipeline in ["pl1", "pl2", "pl3"] {
            publish_with(&pool, pipeline, "PLAY").await;
        }
        insert(
            &pool,
            &key,
            "pipeline",
            Some("p1"),
            Some("pl2"),
            "PLAY",
            "{}",
        )
        .await;
        insert(&pool, &key, "project", Some("p2"), None, "PLAY", "{}").await;

        let dependents = |target: SecretTarget, name: &'static str| {
            let pool = pool.clone();
            async move {
                let id: Option<String> = sqlx::query_scalar(
                    "SELECT id FROM secrets WHERE scope = ?1 AND project_id IS ?2 \
                     AND pipeline_id IS ?3 AND name = ?4",
                )
                .bind(target.scope.as_str())
                .bind(&target.project_id)
                .bind(&target.pipeline_id)
                .bind(name)
                .fetch_optional(&pool)
                .await
                .unwrap();
                let Some(id) = id else {
                    return Vec::new();
                };
                let name = name.to_string();
                crate::credentials::uses_of(&pool, &Stored::Secret { id, name, target })
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|using| using.pipeline_name)
                    .collect::<Vec<_>>()
            }
        };
        // Without a wider fallback, deleting the secret a pipeline resolves to
        // breaks it.
        assert_eq!(
            dependents(target(SecretScope::Project, Some("p2"), None), "PLAY").await,
            vec!["Other app"]
        );
        assert_eq!(
            dependents(
                target(SecretScope::Pipeline, Some("p1"), Some("pl2")),
                "PLAY"
            )
            .await,
            vec!["Beta"]
        );

        insert(&pool, &key, "instance", None, None, "PLAY", "{}").await;
        // pl2 has its own PLAY and p2 has a project PLAY, so only pl1 needs the instance one.
        assert_eq!(
            dependents(SecretTarget::instance(), "PLAY").await,
            vec!["Android"]
        );
        // Once an instance PLAY exists, narrower ones can go: it takes over.
        assert!(
            dependents(target(SecretScope::Project, Some("p2"), None), "PLAY")
                .await
                .is_empty()
        );
        assert!(
            dependents(
                target(SecretScope::Pipeline, Some("p1"), Some("pl2")),
                "PLAY"
            )
            .await
            .is_empty()
        );
        sqlx::query("DELETE FROM secrets WHERE scope = 'instance'")
            .execute(&pool)
            .await
            .unwrap();

        // A project PLAY covers a pipeline-scoped one in that project.
        insert(&pool, &key, "project", Some("p1"), None, "PLAY", "{}").await;
        assert!(
            dependents(
                target(SecretScope::Pipeline, Some("p1"), Some("pl2")),
                "PLAY"
            )
            .await
            .is_empty()
        );
        assert_eq!(
            dependents(target(SecretScope::Project, Some("p1"), None), "PLAY").await,
            vec!["Android"]
        );
        assert!(
            dependents(SecretTarget::instance(), "OTHER")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn an_undecryptable_secret_is_named_and_does_not_break_name_checks() {
        let pool = pool().await;
        let key = vec![7u8; 32];
        insert(&pool, &key, "instance", None, None, "PLAY", "{}").await;
        insert(&pool, &[9u8; 32], "instance", None, None, "BROKEN", "x").await;
        insert(&pool, &[9u8; 32], "instance", None, None, "SHADOWED", "x").await;
        insert(&pool, &key, "project", Some("p1"), None, "SHADOWED", "ok").await;

        let error = resolve_secrets(&pool, &key, "p1", Some("pl1"))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("instance secret BROKEN"));

        assert!(
            secret_name_visible(&pool, "p1", Some("pl1"), "PLAY")
                .await
                .unwrap()
        );
        assert!(
            !secret_name_visible(&pool, "p1", Some("pl1"), "MISSING")
                .await
                .unwrap()
        );
        assert_eq!(
            resolve_secret_value(&pool, &key, "p1", Some("pl1"), "PLAY")
                .await
                .unwrap()
                .as_deref(),
            Some("{}")
        );
        // A broken row that a narrower scope shadows is never decrypted.
        assert_eq!(
            resolve_secret_value(&pool, &key, "p1", Some("pl1"), "SHADOWED")
                .await
                .unwrap()
                .as_deref(),
            Some("ok")
        );
    }
}
