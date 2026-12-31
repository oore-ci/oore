use std::ops::Range;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use oore_contract::{
    Artifact, ArtifactDownloadLinkResponse, CompleteArtifactRequest, CompleteArtifactResponse,
    CreateArtifactRequest, CreateArtifactResponse, ListArtifactsResponse,
    ListBuildArtifactsRequest,
};
use serde::Deserialize;
use sqlx::{QueryBuilder, Row, Sqlite};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::{ProjectPermission, require_project_access};
use crate::retention::load_effective_policy;
use crate::runners::RunnerAuth;
use crate::storage::LocalUploadOutcome;
use crate::util::{
    ApiFailure, ApiResult, api_err, bad_request, conflict, log_internal_err, map_store_error,
    not_found, now_unix, unauthorized,
};

/// Upload URL TTL: 30 minutes for uploads.
pub(crate) const UPLOAD_URL_TTL_SECS: u64 = 30 * 60;

/// Download URL TTL: 15 minutes for downloads.
const DOWNLOAD_URL_TTL_SECS: u64 = 15 * 60;

/// Maximum accepted local artifact upload payload size (512 MiB).
pub const MAX_LOCAL_UPLOAD_BYTES: usize = 512 * 1024 * 1024;

const VALID_ARTIFACT_TYPES: &[&str] = &["apk", "ipa", "app", "aab", "generic"];

/// Keep artifact batches aligned with the maximum build-list page used by the UI.
const MAX_ARTIFACT_BUILD_IDS: usize = 200;

const MAX_PROJECT_ARTIFACT_HISTORY_LIMIT: i64 = 200;

#[derive(Debug, Deserialize)]
pub struct ListProjectArtifactsQuery {
    pub limit: Option<i64>,
}

fn row_to_artifact(row: &sqlx::sqlite::SqliteRow) -> Artifact {
    let metadata_str: String = row.get("metadata");
    let metadata: serde_json::Value = serde_json::from_str(&metadata_str).unwrap_or_default();

    Artifact {
        id: row.get("id"),
        build_id: row.get("build_id"),
        name: row.get("name"),
        artifact_type: row.get("artifact_type"),
        file_path: row.get("file_path"),
        file_size: row.get("file_size"),
        checksum: row.get("checksum"),
        metadata,
        created_at: row.get("created_at"),
        state: row.get("state"),
        expires_at: row.get("expires_at"),
    }
}

pub(crate) async fn require_project_artifact_read(
    pool: &sqlx::SqlitePool,
    auth: &AuthUser,
    project_id: &str,
) -> Result<(), ApiFailure> {
    require_project_access(pool, &auth.0, project_id, ProjectPermission::ReadArtifacts).await?;
    Ok(())
}

pub(crate) fn refuse_expired(expires_at: Option<i64>) -> Result<(), ApiFailure> {
    if expires_at.is_some_and(|expires_at| expires_at <= now_unix()) {
        return Err(api_err(
            StatusCode::GONE,
            "artifact_expired",
            "This artifact has expired",
        ));
    }
    Ok(())
}

/// `POST /v1/runners/{runner_id}/jobs/{job_id}/artifacts` — runner uploads an artifact.
pub async fn create_artifact(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id)): Path<(String, String)>,
    runner_auth: RunnerAuth,
    Json(req): Json<CreateArtifactRequest>,
) -> ApiResult<CreateArtifactResponse> {
    // Prevent cross-runner access
    runner_auth.require(&runner_id)?;

    if !VALID_ARTIFACT_TYPES.contains(&req.artifact_type.as_str()) {
        return Err(bad_request(
            "invalid_artifact_type",
            format!(
                "artifact_type must be one of: {}",
                VALID_ARTIFACT_TYPES.join(", ")
            ),
        ));
    }

    let name = req.name.trim();
    // The name is also the last part of the path in storage.
    if name.is_empty()
        || name.len() > 255
        || name.contains(['/', '\\', '\0'])
        || matches!(name, "." | "..")
    {
        return Err(bad_request(
            "invalid_name",
            "Artifact name must be 1-255 characters, must not contain path separators and must not be \".\" or \"..\"",
        ));
    }

    let pool = state.db.clone();

    let project_id = crate::runners::require_assigned_build(&pool, &runner_id, &job_id)
        .await?
        .project_id;
    let build_id = job_id;
    let checksum = req
        .checksum
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Deduplicate artifacts within a build by checksum when available.
    // This avoids duplicate attachments when the same file is discovered more than once.
    if let Some(checksum_value) = &checksum
        && let Some(existing_row) = sqlx::query(
            "SELECT * FROM artifacts WHERE build_id = ?1 AND checksum = ?2 AND state = 'available' \
             ORDER BY created_at ASC LIMIT 1",
        )
        .bind(&build_id)
        .bind(checksum_value)
        .fetch_optional(&pool)
        .await
        .map_err(map_store_error("Failed to create artifact"))?
    {
        let artifact = row_to_artifact(&existing_row);
        info!(
            build_id = %build_id,
            checksum = %checksum_value,
            artifact_id = %artifact.id,
            "artifact deduplicated by checksum"
        );
        return Ok(Json(CreateArtifactResponse {
            artifact,
            upload_url: String::new(),
        }));
    }

    let artifact_id = Uuid::new_v4().to_string();
    let now = now_unix();

    // S3 key format: artifacts/{build_id}/{artifact_id}/{name}
    let file_path = format!("artifacts/{build_id}/{artifact_id}/{name}");

    let metadata_str = serde_json::to_string(&req.metadata).unwrap_or_else(|_| "{}".to_string());

    // Generate upload URL first — if this fails we avoid leaving an orphan DB row.
    let upload_url = {
        let storage = state.storage.read().await.clone();
        storage
            .generate_upload_url(&file_path, UPLOAD_URL_TTL_SECS)
            .await
            .map_err(log_internal_err(
                "storage_error",
                "Failed to generate upload URL",
            ))?
            .unwrap_or_default()
    };

    // Compute artifact expiry from effective retention policy (project override > global)
    let expires_at: Option<i64> = match load_effective_policy(&pool, &project_id).await {
        Ok(policy) => policy
            .artifact_ttl_days
            .map(|days| now.saturating_add(days.saturating_mul(86400))),
        Err(e) => {
            error!(error = %e, "failed to load retention policy for artifact TTL; defaulting to no expiry");
            None
        }
    };

    sqlx::query(
        "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, file_size, checksum, metadata, created_at, expires_at, state) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'pending')",
    )
    .bind(&artifact_id)
    .bind(&build_id)
    .bind(name)
    .bind(&req.artifact_type)
    .bind(&file_path)
    .bind(req.file_size)
    .bind(&checksum)
    .bind(&metadata_str)
    .bind(now)
    .bind(expires_at)
    .execute(&pool)
    .await
    .map_err(map_store_error("Failed to create artifact"))?;

    info!(
        artifact_id = %artifact_id,
        build_id = %build_id,
        name = %name,
        artifact_type = %req.artifact_type,
        "artifact created"
    );

    let artifact = Artifact {
        id: artifact_id,
        build_id,
        name: name.to_string(),
        artifact_type: req.artifact_type,
        file_path,
        file_size: req.file_size,
        checksum,
        metadata: req.metadata,
        created_at: now,
        state: "pending".to_string(),
        expires_at,
    };

    Ok(Json(CreateArtifactResponse {
        artifact,
        upload_url,
    }))
}

/// Ends a pending upload. `None` when it is not pending any more, or is not
/// one of this runner's.
async fn end_upload(
    pool: &sqlx::SqlitePool,
    runner_id: &str,
    job_id: &str,
    artifact_id: &str,
    state: &str,
    error_message: Option<&str>,
) -> Result<Option<Artifact>, ApiFailure> {
    let row = sqlx::query(
        "UPDATE artifacts SET state = ?1, finalized_at = ?2, error_message = ?3 \
         WHERE id = ?4 AND build_id = ?5 AND state = 'pending' \
         AND EXISTS (SELECT 1 FROM builds WHERE id = ?5 AND runner_id = ?6) \
         RETURNING *",
    )
    .bind(state)
    .bind(now_unix())
    .bind(error_message)
    .bind(artifact_id)
    .bind(job_id)
    .bind(runner_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to finalize artifact"))?;
    Ok(row.as_ref().map(row_to_artifact))
}

fn not_pending() -> ApiFailure {
    conflict(
        "artifact_not_pending",
        "Artifact is not pending or does not belong to this runner job",
    )
}

/// Why the stored file is not the one that was announced, or `None` when it is.
async fn upload_fault(
    state: &AppState,
    file_path: &str,
    file_size: Option<i64>,
    checksum: Option<&str>,
) -> Result<Option<String>, ApiFailure> {
    let storage = state.storage.read().await.clone();
    let stored = storage
        .stored_file(file_path, checksum.is_some())
        .await
        .map_err(log_internal_err(
            "storage_error",
            "Failed to check the uploaded file",
        ))?;
    let Some(stored) = stored else {
        return Ok(Some("The file was never uploaded".to_string()));
    };
    if let (Some(announced), Some(size)) = (file_size, stored.size)
        && announced != size
    {
        return Ok(Some(format!(
            "The uploaded file has {size} bytes, not the {announced} that were announced"
        )));
    }
    if let (Some(announced), Some(sha256)) = (checksum, stored.sha256)
        && !announced.eq_ignore_ascii_case(&sha256)
    {
        return Ok(Some(
            "The uploaded file does not have the announced checksum".to_string(),
        ));
    }
    Ok(None)
}

/// Deletes what an upload that failed has stored. The runner waits for this,
/// so it does not wait long for a store that does not answer.
async fn remove_failed_upload(state: &AppState, artifact_id: &str, file_path: &str) {
    let storage = state.storage.read().await.clone();
    let removed = tokio::time::timeout(
        crate::storage::UPLOAD_END_LIMIT,
        storage.delete_object(file_path),
    );
    match removed.await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            warn!(%artifact_id, %file_path, %error, "failed to delete the file of a failed upload");
        }
        Err(_) => {
            warn!(%artifact_id, %file_path, "storage did not delete the file of a failed upload in time");
        }
    }
}

/// `POST .../artifacts/{artifact_id}/complete`: offers the file, once what is
/// stored is what the runner announced.
pub async fn complete_artifact(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id, artifact_id)): Path<(String, String, String)>,
    runner_auth: RunnerAuth,
    Json(req): Json<CompleteArtifactRequest>,
) -> ApiResult<CompleteArtifactResponse> {
    runner_auth.require(&runner_id)?;
    let pool = &state.db;
    let announced: Option<(String, String, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT a.state, a.file_path, a.file_size, a.checksum FROM artifacts a \
         JOIN builds b ON b.id = a.build_id \
         WHERE a.id = ?1 AND a.build_id = ?2 AND b.runner_id = ?3",
    )
    .bind(&artifact_id)
    .bind(&job_id)
    .bind(&runner_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to finalize artifact"))?;
    let Some((upload_state, file_path, file_size, checksum)) = announced else {
        return Err(not_pending());
    };
    if upload_state == "failed" {
        // The file came after Oore gave up on it, and nothing points to it.
        remove_failed_upload(&state, &artifact_id, &file_path).await;
    }
    if upload_state != "pending" {
        return Err(not_pending());
    }

    if let Some(fault) = upload_fault(&state, &file_path, file_size, checksum.as_deref()).await? {
        end_upload(
            pool,
            &runner_id,
            &job_id,
            &artifact_id,
            "failed",
            Some(&fault),
        )
        .await?
        .ok_or_else(not_pending)?;
        remove_failed_upload(&state, &artifact_id, &file_path).await;
        warn!(%artifact_id, build_id = %job_id, %fault, "refused an upload");
        return Err(conflict("artifact_upload_mismatch", fault));
    }

    let artifact = end_upload(
        pool,
        &runner_id,
        &job_id,
        &artifact_id,
        "available",
        req.error_message.as_deref(),
    )
    .await?
    .ok_or_else(not_pending)?;
    crate::artifact_sizes::record_artifact_size(pool, &artifact_id).await;
    Ok(Json(CompleteArtifactResponse { artifact }))
}

/// `POST .../artifacts/{artifact_id}/abort`: gives an upload up, with whatever
/// was stored of it.
pub async fn abort_artifact(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id, artifact_id)): Path<(String, String, String)>,
    runner_auth: RunnerAuth,
    Json(req): Json<CompleteArtifactRequest>,
) -> ApiResult<CompleteArtifactResponse> {
    runner_auth.require(&runner_id)?;
    let artifact = end_upload(
        &state.db,
        &runner_id,
        &job_id,
        &artifact_id,
        "failed",
        req.error_message.as_deref(),
    )
    .await?
    .ok_or_else(not_pending)?;
    remove_failed_upload(&state, &artifact.id, &artifact.file_path).await;
    Ok(Json(CompleteArtifactResponse { artifact }))
}

/// `GET /v1/builds/{build_id}/artifacts` — list artifacts for a build.
pub async fn list_artifacts(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(build_id): Path<String>,
) -> ApiResult<ListArtifactsResponse> {
    let pool = state.db.clone();

    let project_id = crate::logs::load_build_project_id(&pool, &build_id).await?;
    require_project_artifact_read(&pool, &auth, &project_id).await?;

    let rows = sqlx::query("SELECT * FROM artifacts WHERE build_id = ?1 AND state = 'available' ORDER BY created_at ASC")
        .bind(&build_id)
        .fetch_all(&pool)
        .await
        .map_err(map_store_error("Failed to list artifacts"))?;

    let artifacts = rows.iter().map(row_to_artifact).collect();

    Ok(Json(ListArtifactsResponse { artifacts }))
}

/// `GET /v1/projects/{project_id}/artifacts` — list available artifacts for a project.
pub async fn list_project_artifacts(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Query(params): Query<ListProjectArtifactsQuery>,
) -> ApiResult<ListArtifactsResponse> {
    let pool = state.db.clone();
    require_project_artifact_read(&pool, &auth, &project_id).await?;

    if params.limit.is_some_and(|limit| limit <= 0) {
        return Err(bad_request(
            "invalid_input",
            "limit must be greater than zero",
        ));
    }
    let limit = params
        .limit
        .map(|limit| limit.min(MAX_PROJECT_ARTIFACT_HISTORY_LIMIT))
        .unwrap_or(MAX_PROJECT_ARTIFACT_HISTORY_LIMIT);

    let rows = sqlx::query(
        "SELECT a.* FROM artifacts a \
         JOIN builds b ON b.id = a.build_id \
         WHERE b.project_id = ?1 AND a.state = 'available' \
         ORDER BY a.created_at DESC, a.id DESC LIMIT ?2",
    )
    .bind(&project_id)
    .bind(limit)
    .fetch_all(&pool)
    .await
    .map_err(map_store_error("Failed to list project artifacts"))?;

    let artifacts = rows.iter().map(row_to_artifact).collect();
    Ok(Json(ListArtifactsResponse { artifacts }))
}

/// `POST /v1/artifacts/query` — list available artifacts for a bounded build set.
pub async fn list_build_artifacts(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<ListBuildArtifactsRequest>,
) -> ApiResult<ListArtifactsResponse> {
    if req.build_ids.len() > MAX_ARTIFACT_BUILD_IDS {
        return Err(bad_request(
            "too_many_build_ids",
            format!("At most {MAX_ARTIFACT_BUILD_IDS} build IDs may be requested"),
        ));
    }

    let mut build_ids = req
        .build_ids
        .into_iter()
        .filter(|id| !id.trim().is_empty())
        .collect::<Vec<_>>();
    build_ids.sort_unstable();
    build_ids.dedup();
    if build_ids.is_empty() {
        return Ok(Json(ListArtifactsResponse { artifacts: vec![] }));
    }

    let pool = state.db.clone();
    let is_instance_admin = auth.0.role == "owner" || auth.0.role == "admin";

    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT a.* FROM artifacts a JOIN builds b ON b.id = a.build_id \
         WHERE a.state = 'available' AND b.id IN (",
    );
    {
        let mut ids = query.separated(", ");
        for build_id in &build_ids {
            ids.push_bind(build_id);
        }
    }
    query.push(")");

    // Every project role can read artifacts. Instance owners/admins have implicit
    // access; all other identities must still have an explicit project membership.
    crate::project_rbac::push_visible_projects(
        &mut query,
        "b.project_id",
        (!is_instance_admin).then_some(auth.0.user_id.as_str()),
    );
    query.push(" ORDER BY a.created_at DESC");

    let rows = query
        .build()
        .fetch_all(&pool)
        .await
        .map_err(map_store_error("Failed to list artifacts"))?;

    let artifacts = rows.iter().map(row_to_artifact).collect();
    Ok(Json(ListArtifactsResponse { artifacts }))
}

/// `POST /v1/artifacts/{artifact_id}/download-link` — generate a download link.
pub async fn generate_download_link(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(artifact_id): Path<String>,
) -> ApiResult<ArtifactDownloadLinkResponse> {
    let pool = state.db.clone();

    let row = sqlx::query(
        "SELECT a.*, b.project_id AS project_id \
         FROM artifacts a \
         JOIN builds b ON b.id = a.build_id \
         WHERE a.id = ?1 AND a.state = 'available'",
    )
    .bind(&artifact_id)
    .fetch_optional(&pool)
    .await
    .map_err(map_store_error("Failed to fetch artifact"))?
    .ok_or_else(|| not_found("not_found", "Artifact not found"))?;

    let project_id: String = row.get("project_id");
    require_project_artifact_read(&pool, &auth, &project_id).await?;

    refuse_expired(row.get("expires_at"))?;

    let file_path: String = row.get("file_path");

    let download_url = {
        let storage = state.storage.read().await.clone();
        storage
            .generate_download_url(&file_path, DOWNLOAD_URL_TTL_SECS)
            .await
            .map_err(log_internal_err(
                "storage_error",
                "Failed to generate download URL",
            ))?
            .ok_or_else(|| {
                api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "storage_not_configured",
                    "Artifact storage backend is not configured.",
                )
            })?
    };

    let now = now_unix();
    let expires_at = now + DOWNLOAD_URL_TTL_SECS as i64;

    let details = serde_json::json!({
        "artifact_id": artifact_id,
        "file_path": file_path,
        "expires_at": expires_at,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "artifact_download_link_generated",
        "artifact",
        Some(&artifact_id),
        Some(&details),
    )
    .await;

    info!(
        artifact_id = %artifact_id,
        user = %auth.0.email,
        "download link generated"
    );

    Ok(Json(ArtifactDownloadLinkResponse {
        download_url,
        expires_at,
    }))
}

/// `PUT /v1/artifacts/local-upload/{token}` — signed local artifact upload endpoint.
///
/// Used only when local artifact storage backend is active.
pub async fn upload_local_artifact(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    request: Request,
) -> Result<StatusCode, ApiFailure> {
    let client = {
        let storage = state.storage.read().await;
        storage.local_client()
    };

    let invalid_token =
        || unauthorized("invalid_upload_token", "Upload token is invalid or expired");
    let Some(client) = client else {
        return Err(invalid_token());
    };

    let outcome = client
        .handle_upload(&token, request.into_body(), MAX_LOCAL_UPLOAD_BYTES)
        .await
        .map_err(log_internal_err(
            "storage_error",
            "Failed to store artifact",
        ))?;

    match outcome {
        LocalUploadOutcome::Stored(key) => {
            // The runner may have given up while the last bytes were on their
            // way. Its file went before this one came, so remove this one.
            let artifact_id = key.split('/').nth(2).unwrap_or_default();
            let wanted: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM artifacts WHERE id = ?1 AND state != 'failed')",
            )
            .bind(artifact_id)
            .fetch_one(&state.db)
            .await
            .map_err(map_store_error("Failed to store artifact"))?;
            if !wanted {
                // From where it was stored, also when the storage was changed.
                if let Err(error) = client.delete_file(&key).await {
                    warn!(%artifact_id, %key, %error, "failed to delete a late upload");
                }
                return Err(invalid_token());
            }
            Ok(StatusCode::OK)
        }
        LocalUploadOutcome::InvalidToken => Err(invalid_token()),
        LocalUploadOutcome::TooLarge => Err(api_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("Upload exceeds {} bytes", MAX_LOCAL_UPLOAD_BYTES),
        )),
    }
}

/// The part of a file a request asks for. `None` for all of it, also when the
/// range is malformed, is a list, or belongs to other bytes than `etag`.
/// `Some(None)` when the file has no such part.
fn requested_range(headers: &HeaderMap, size: u64, etag: &str) -> Option<Option<Range<u64>>> {
    let mut values = headers.get_all(header::RANGE).iter();
    let value = values.next()?.to_str().ok()?;
    let other_bytes = headers
        .get(header::IF_RANGE)
        .is_some_and(|known| known != etag);
    if values.next().is_some() || other_bytes || size == 0 {
        return None;
    }
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| text.parse().unwrap_or(u64::MAX))
    };
    let (unit, range) = value.split_once('=')?;
    let (first, last) = range.trim().split_once('-')?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return None;
    }
    if first.is_empty() {
        let length: u64 = number(last)?;
        return Some((length > 0).then(|| size.saturating_sub(length)..size));
    }
    let start = number(first)?;
    let end = if last.is_empty() {
        size
    } else {
        let last = number(last)?;
        if last < start {
            return None;
        }
        last.saturating_add(1).min(size)
    };
    Some((start < size).then_some(start..end))
}

/// Whether the client continues other bytes than `etag`. Android's download
/// manager sends `If-Match` to resume.
fn wants_other_bytes(headers: &HeaderMap, etag: &str) -> bool {
    let mut known = headers.get_all(header::IF_MATCH).iter().peekable();
    known.peek().is_some()
        && !known
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|known| ["*", etag].contains(&known.trim()))
}

/// `GET /v1/artifacts/local-download/{token}` — signed local artifact download endpoint.
///
/// Used only when local artifact storage backend is active. A client whose
/// connection broke can ask for the rest with `Range`, as long as the link works.
pub async fn download_local_artifact(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, ApiFailure> {
    let client = {
        let storage = state.storage.read().await;
        storage.local_client()
    };
    let payload = match client {
        Some(client) => client
            .handle_download(&token)
            .await
            .map_err(log_internal_err("storage_error", "Failed to load artifact"))?,
        None => None,
    };

    let Some(payload) = payload else {
        return Err(not_found(
            "not_found",
            "Artifact not found or download token expired",
        ));
    };

    let size = payload.size;
    let etag = HeaderValue::from_str(&payload.etag).expect("a quoted hash is a header value");
    if wants_other_bytes(&headers, &payload.etag) {
        return Ok((StatusCode::PRECONDITION_FAILED, [(header::ETAG, etag)]).into_response());
    }
    // `Range` only has a meaning for GET.
    let range = match requested_range(&headers, size, &payload.etag) {
        Some(range) if method == Method::GET => range.map(Some),
        _ => Some(None),
    };
    let Some(range) = range else {
        let content_range = format!("bytes */{size}");
        return Ok((
            StatusCode::RANGE_NOT_SATISFIABLE,
            [(header::CONTENT_RANGE, content_range)],
        )
            .into_response());
    };
    let status = if range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let content_range = range
        .as_ref()
        .map(|range| format!("bytes {}-{}/{size}", range.start, range.end - 1));
    let range = range.unwrap_or(0..size);
    let length = range.end - range.start;
    // Quotes and backslashes in a name are escaped.
    let disposition = format!(
        "attachment; filename=\"{}\"",
        payload.file_name.replace(['"', '\\'], "_")
    );
    let body = payload
        .into_body(range)
        .await
        .map_err(log_internal_err("storage_error", "Failed to load artifact"))?;

    let mut response = (status, body).into_response();
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        response_headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response_headers.insert(header::CONTENT_LENGTH, length.into());
    response_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response_headers.insert(header::ETAG, etag);
    if let Some(value) = content_range.and_then(|value| value.parse().ok()) {
        response_headers.insert(header::CONTENT_RANGE, value);
    }
    Ok(response)
}

#[cfg(test)]
pub(crate) mod upload_tests;

#[cfg(test)]
mod migration_tests {
    use sqlx::SqlitePool;

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn allowing_app_bundles_keeps_artifacts_and_their_references() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let migrator = &crate::store::MIGRATOR;
        // Everything before 068_aab_artifact_type.sql.
        migrator.run_to(67, &pool).await.unwrap();
        for statement in [
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'App', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'release', 0, 0)",
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
             queued_at, created_at, updated_at) \
             VALUES ('b1', 'p1', 'pl1', 1, 'succeeded', 'manual', 0, 0, 0)",
            "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, checksum, created_at, state) \
             VALUES ('a1', 'b1', 'app-release.aab', 'generic', 'k1', 'c1', 0, 'available')",
            "INSERT INTO artifact_download_tokens (id, artifact_id, token_hash, prefix, created_by, expires_at, created_at) \
             VALUES ('t1', 'a1', 'h', 'p', 'u1', 9999999999, 0)",
            "INSERT INTO releases (id, project_id, build_id, artifact_id, store, track, state, created_at, updated_at) \
             VALUES ('r1', 'p1', 'b1', 'a1', 'google_play', 'internal', 'complete', 0, 0)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }

        migrator.run(&pool).await.unwrap();

        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM artifact_download_tokens WHERE artifact_id = 'a1'"
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM releases WHERE artifact_id = 'a1'"
            )
            .await,
            1
        );
        assert_eq!(count(&pool, "PRAGMA foreign_keys").await, 1);
        assert!(
            sqlx::query("PRAGMA foreign_key_check")
                .fetch_all(&pool)
                .await
                .unwrap()
                .is_empty()
        );
        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(integrity, "ok");
        sqlx::query(
            "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, created_at) \
             VALUES ('a2', 'b1', 'app-release-2.aab', 'aab', 'k2', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            sqlx::query(
                "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, created_at) \
                 VALUES ('a3', 'b1', 'x', 'zip', 'k3', 0)",
            )
            .execute(&pool)
            .await
            .is_err()
        );
        // Deleting still cascades, so foreign keys point at the new table.
        sqlx::query("DELETE FROM artifacts WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM artifact_download_tokens").await,
            0
        );
    }
}

#[cfg(test)]
mod download_tests {
    use reqwest::header::{HeaderMap, HeaderValue};
    use reqwest::{Method, Response};
    use sqlx::SqlitePool;

    use crate::testers::tests::daemon_with_files;

    async fn send(method: Method, url: &str, headers: &[(&'static str, &str)]) -> Response {
        let mut sent = HeaderMap::new();
        for (name, value) in headers {
            sent.append(*name, HeaderValue::from_str(value).unwrap());
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let request = client.request(method, url).headers(sent);
        request.send().await.unwrap()
    }

    async fn get(url: &str, headers: &[(&'static str, &str)]) -> Response {
        send(Method::GET, url, headers).await
    }

    fn header<'a>(response: &'a Response, name: &str) -> &'a str {
        response
            .headers()
            .get(name)
            .map_or("", |value| value.to_str().unwrap())
    }

    /// A link as a person shares it.
    async fn share(base: &str, pool: &SqlitePool, artifact: &str, once: bool) -> String {
        let token = crate::artifact_tokens::create_download_token(
            pool,
            artifact,
            "dev",
            600,
            once,
            "share_link",
        )
        .await
        .unwrap()
        .1;
        format!("{base}/install/artifact/{token}")
    }

    /// The file behind a link, on this daemon instead of its public address.
    async fn file_behind(base: &str, link: &str) -> String {
        let response = get(link, &[]).await;
        assert_eq!(response.status(), 307);
        let file = header(&response, "location");
        format!(
            "{base}{}",
            file.strip_prefix("https://oore.example.com").unwrap()
        )
    }

    fn store(dir: &tempfile::TempDir, artifact: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join("artifacts/x").join(artifact);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A new file in its place, like an upload.
        std::fs::write(path.with_extension("tmp"), bytes).unwrap();
        std::fs::rename(path.with_extension("tmp"), &path).unwrap();
        path
    }

    #[tokio::test]
    async fn a_file_that_may_stay_longer_than_time_itself_never_expires() {
        let (base, pool, _dir) = daemon_with_files().await;
        sqlx::query(
            "INSERT INTO runners (id, name, token_hash, status, created_at, updated_at) \
             VALUES ('r1', 'mac', ?1, 'online', 0, 0)",
        )
        .bind(crate::token::hash_token("runner-token"))
        .execute(&pool)
        .await
        .unwrap();
        for statement in [
            "UPDATE builds SET status = 'running', runner_id = 'r1' WHERE id = 'b1'",
            // Stored before the API refused such a number.
            "INSERT INTO retention_policy (id, enabled, artifact_ttl_days, cleanup_target, \
             created_at, updated_at) VALUES (1, 1, 9223372036854775807, 'full', 0, 0)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let answer: serde_json::Value = reqwest::Client::new()
            .post(format!("{base}/v1/runners/r1/jobs/b1/artifacts"))
            .bearer_auth("runner-token")
            .json(&serde_json::json!({ "name": "new.apk", "artifact_type": "apk" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(answer["artifact"]["expires_at"], i64::MAX, "{answer}");
    }

    #[tokio::test]
    async fn a_download_answers_ranges_like_any_file_server() {
        let (base, pool, dir) = daemon_with_files().await;
        store(&dir, "apk", b"0123456789");
        let url = file_behind(&base, &share(&base, &pool, "apk", false).await).await;
        let full = get(&url, &[]).await;
        let etag = header(&full, "etag").to_string();
        assert_eq!(full.status(), 200);
        assert_eq!(header(&full, "content-length"), "10");
        assert_eq!(header(&full, "accept-ranges"), "bytes");
        assert_eq!(header(&full, "content-type"), "application/octet-stream");
        assert_eq!(
            header(&full, "content-disposition"),
            "attachment; filename=\"apk\""
        );
        assert_eq!(full.bytes().await.unwrap(), &b"0123456789"[..]);

        for (range, part, content_range) in [
            ("bytes=4-", "456789", "bytes 4-9/10"),
            ("bytes=0-", "0123456789", "bytes 0-9/10"),
            ("bytes=2-4", "234", "bytes 2-4/10"),
            ("bytes=9-9", "9", "bytes 9-9/10"),
            ("bytes=7-99999999999999999999999", "789", "bytes 7-9/10"),
            ("bytes=-3", "789", "bytes 7-9/10"),
            ("bytes=-30", "0123456789", "bytes 0-9/10"),
            ("Bytes = 4-5", "45", "bytes 4-5/10"),
        ] {
            let response = get(&url, &[("range", range), ("if-range", &etag)]).await;
            assert_eq!(response.status(), 206, "{range}");
            assert_eq!(header(&response, "content-range"), content_range);
            assert_eq!(header(&response, "etag"), etag);
            assert_eq!(header(&response, "content-disposition"), {
                "attachment; filename=\"apk\""
            });
            assert_eq!(response.content_length(), Some(part.len() as u64));
            assert_eq!(response.text().await.unwrap(), part, "{range}");
        }
        for range in ["bytes=10-", "bytes=99999999999999999999999-", "bytes=-0"] {
            let response = get(&url, &[("range", range)]).await;
            assert_eq!(response.status(), 416, "{range}");
            assert_eq!(header(&response, "content-range"), "bytes */10");
        }
        // The whole file, as before, for what is not one plain range.
        for range in [
            "bytes=0-1,4-5",
            "bytes=5-2",
            "bytes=-",
            "bytes=",
            "bytes",
            "bytes=+1-2",
            "bytes=a-b",
            "items=0-1",
            "",
        ] {
            let response = get(&url, &[("range", range)]).await;
            assert_eq!(response.status(), 200, "{range}");
            assert_eq!(header(&response, "content-range"), "");
            assert_eq!(response.text().await.unwrap(), "0123456789", "{range}");
        }
        let twice = get(&url, &[("range", "bytes=1-2"), ("range", "bytes=3-4")]).await;
        assert_eq!(twice.status(), 200);

        let head = send(Method::HEAD, &url, &[("range", "bytes=4-")]).await;
        assert_eq!(head.status(), 200);
        assert_eq!(header(&head, "content-length"), "10");
        assert_eq!(header(&head, "etag"), etag);

        store(&dir, "apk", b"");
        for range in [&[][..], &[("range", "bytes=0-")], &[("range", "bytes=-5")]] {
            let empty = get(&url, range).await;
            assert_eq!(empty.status(), 200);
            assert_eq!(header(&empty, "content-length"), "0");
            assert_eq!(empty.bytes().await.unwrap().len(), 0);
        }
    }

    #[tokio::test]
    async fn a_resumed_install_link_counts_once_and_keeps_its_limits() {
        let (base, pool, dir) = daemon_with_files().await;
        store(&dir, "apk", b"0123456789");
        let installs = || async {
            let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM artifact_installs");
            count.fetch_one(&pool).await.unwrap()
        };
        // Android's download manager resumes from the link, not from the file.
        let link = share(&base, &pool, "apk", false).await;
        let etag = {
            let file = file_behind(&base, &link).await;
            header(&get(&file, &[]).await, "etag").to_string()
        };
        assert_eq!(installs().await, 1);
        let resume = [("range", "bytes=6-"), ("if-match", etag.as_str())];
        let redirect = get(&link, &resume).await;
        assert_eq!(redirect.status(), 307);
        let file = file_behind(&base, &link).await;
        let rest = get(&file, &resume).await;
        assert_eq!(rest.status(), 206);
        assert_eq!(rest.text().await.unwrap(), "6789");
        assert_eq!(installs().await, 1);

        // A one-time link stays used. A browser goes on with the file's link.
        let once = share(&base, &pool, "apk", true).await;
        let file = file_behind(&base, &once).await;
        assert_eq!(get(&file, &resume).await.status(), 206);
        assert_eq!(get(&once, &resume).await.status(), 401);
        assert_eq!(installs().await, 2);

        // A revoked or expired link does not resume either.
        sqlx::query("UPDATE artifact_download_tokens SET expires_at = 1")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(get(&link, &resume).await.status(), 401);
        let unknown = format!("{base}/install/download/unknown");
        let refused = get(&unknown, &resume).await;
        assert_eq!(refused.status(), 404);
        assert_eq!(header(&refused, "accept-ranges"), "");
    }

    #[tokio::test]
    async fn a_resumed_download_never_mixes_two_files() {
        let (base, pool, dir) = daemon_with_files().await;
        let path = store(&dir, "ipa", b"0123456789");
        let url = file_behind(&base, &share(&base, &pool, "ipa", false).await).await;
        let etag = header(&get(&url, &[]).await, "etag").to_string();
        let weak = format!("W/{etag}");
        for known in [weak.as_str(), "\"other\"", "Wed, 21 Oct 2026 07:28:00 GMT"] {
            let response = get(&url, &[("range", "bytes=4-"), ("if-range", known)]).await;
            assert_eq!(response.status(), 200, "{known}");
            assert_eq!(response.text().await.unwrap(), "0123456789");
        }
        let any = format!("\"other\", {etag}");
        for known in [any.as_str(), "*"] {
            let response = get(&url, &[("range", "bytes=4-"), ("if-match", known)]).await;
            assert_eq!(response.status(), 206, "{known}");
        }

        store(&dir, "ipa", b"abcdefghij");
        let restarted = get(&url, &[("range", "bytes=4-"), ("if-range", &etag)]).await;
        assert_eq!(restarted.status(), 200);
        assert_ne!(header(&restarted, "etag"), etag);
        assert_eq!(restarted.text().await.unwrap(), "abcdefghij");
        let refused = get(&url, &[("range", "bytes=4-"), ("if-match", &etag)]).await;
        assert_eq!(refused.status(), 412);

        std::fs::remove_file(path).unwrap();
        let gone = get(&url, &[("range", "bytes=4-"), ("if-range", &etag)]).await;
        assert_eq!(gone.status(), 404);
    }

    #[tokio::test]
    async fn a_file_that_changes_during_a_download_is_whole_or_an_error() {
        // More than the sockets and buffers on the way hold.
        const SIZE: usize = 32 * 1024 * 1024;
        let (base, pool, dir) = daemon_with_files().await;
        let url = file_behind(&base, &share(&base, &pool, "ipa", false).await).await;

        let path = store(&dir, "ipa", &vec![1; SIZE]);
        let replaced = get(&url, &[]).await;
        store(&dir, "ipa", &vec![2; SIZE]);
        let deleted = get(&url, &[]).await;
        std::fs::remove_file(&path).unwrap();
        assert!(replaced.bytes().await.unwrap() == vec![1; SIZE]);
        assert!(deleted.bytes().await.unwrap() == vec![2; SIZE]);

        store(&dir, "ipa", &vec![3; SIZE]);
        let truncated = get(&url, &[]).await;
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(10).unwrap();
        assert!(truncated.bytes().await.is_err());
    }
}
