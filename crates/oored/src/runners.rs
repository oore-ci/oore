use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use oore_contract::{
    BuildDetailResponse, BuildStatus, ClaimJobRequest, ClaimJobResponse, ClaimedJob,
    CreateRunnerInviteResponse, JobStatusResponse, JoinRunnerRequest, ListRunnersResponse,
    MAX_RUNNER_CONCURRENT_BUILDS, RUNNER_JOIN_CODE_PREFIX, RUNNER_PROTOCOL_VERSION,
    RegisterRunnerRequest, RegisterRunnerResponse, ReportBuildIdentityRequest, Runner,
    RunnerDiskPressure, RunnerHeartbeatRequest, RunnerHeartbeatResponse, RunnerMetrics,
    RunnerStatus, RunnerToolchainCheck, UpdateJobStatusRequest, UpdateRunnerRequest,
    UpdateRunnerResponse, effective_runner_labels, normalize_runner_labels, runner_disk_pressure,
};
use serde::Deserialize;
use sqlx::{QueryBuilder, Row, Sqlite, SqliteConnection, SqlitePool};
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use tracing::{info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::builds::{BuildClaim, RunnerResults, fetch_build_events, transition_build_with_results};
use crate::extractors::AuthUser;
use crate::incidents::{self, IncidentInput};
use crate::rbac::check_permission;
use crate::token::{generate_token, hash_token};
use crate::util::{
    ApiFailure, ApiResult, bad_request, conflict, extract_bearer, forbidden, map_store_error,
    not_found, now_unix, unauthorized,
};

/// Resolve the pipeline for a currently assigned job. Signing bundles are
/// available only while the build is assigned or running; requeue and terminal
/// transitions revoke `runner_id` atomically in the build state machine.
pub(crate) async fn require_active_job_signing_grant(
    pool: &sqlx::SqlitePool,
    job_id: &str,
    runner_id: &str,
    headers: &HeaderMap,
) -> Result<String, ApiFailure> {
    let row = sqlx::query(
        "SELECT pipeline_id, status, runner_id, signing_token_hash FROM builds WHERE id = ?1",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await
    .map_err(crate::util::map_store_error(
        "Failed to authorize runner job",
    ))?
    .ok_or_else(|| not_found("not_found", "Build not found"))?;

    let status: String = row.get("status");
    if !matches!(status.as_str(), "assigned" | "running") {
        return Err(conflict(
            "job_not_active",
            "Signing material is available only while the job is active",
        ));
    }

    let assigned_runner: Option<String> = row.get("runner_id");
    if assigned_runner.as_deref() != Some(runner_id) {
        return Err(forbidden(
            "runner_mismatch",
            "This build is not assigned to your runner",
        ));
    }

    let supplied_token = headers
        .get("x-oore-signing-token")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            unauthorized(
                "signing_grant_required",
                "A job-scoped signing grant is required",
            )
        })?;
    let expected_hash: Option<String> = row.get("signing_token_hash");
    let supplied_hash = hash_token(supplied_token);
    if expected_hash.as_deref() != Some(supplied_hash.as_str()) {
        return Err(unauthorized(
            "invalid_signing_grant",
            "The job-scoped signing grant is invalid or expired",
        ));
    }

    Ok(row.get("pipeline_id"))
}

/// The status, project and pipeline of a build, for the runner it is assigned
/// to. Any other runner is refused.
pub(crate) struct AssignedBuild {
    pub status: String,
    pub project_id: String,
    pub pipeline_id: String,
}

pub(crate) async fn require_assigned_build(
    pool: &sqlx::SqlitePool,
    runner_id: &str,
    build_id: &str,
) -> Result<AssignedBuild, ApiFailure> {
    let row =
        sqlx::query("SELECT runner_id, status, project_id, pipeline_id FROM builds WHERE id = ?1")
            .bind(build_id)
            .fetch_optional(pool)
            .await
            .map_err(map_store_error("Failed to fetch build"))?
            .ok_or_else(|| not_found("not_found", "Build not found"))?;
    if row.get::<Option<String>, _>("runner_id").as_deref() != Some(runner_id) {
        return Err(forbidden(
            "runner_mismatch",
            "This build is not assigned to your runner",
        ));
    }
    Ok(AssignedBuild {
        status: row.get("status"),
        project_id: row.get("project_id"),
        pipeline_id: row.get("pipeline_id"),
    })
}

/// Authenticated runner identity extracted from Bearer token.
pub struct RunnerAuth {
    pub runner_id: String,
    pub runner_name: String,
}

impl RunnerAuth {
    /// Refuses a token that belongs to another runner than the path names.
    pub(crate) fn require(&self, runner_id: &str) -> Result<(), ApiFailure> {
        if self.runner_id != runner_id {
            return Err(forbidden(
                "runner_mismatch",
                "Runner token does not match the requested runner ID",
            ));
        }
        Ok(())
    }
}

impl FromRequestParts<Arc<AppState>> for RunnerAuth {
    type Rejection = ApiFailure;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let token = extract_bearer(&parts.headers)
            .ok_or_else(|| unauthorized("missing_auth", "Authorization header required"))?;

        let token_hash = hash_token(token);

        let pool = &state.db;

        let row = sqlx::query("SELECT id, name FROM runners WHERE token_hash = ?1")
            .bind(&token_hash)
            .fetch_optional(pool)
            .await
            .map_err(map_store_error("Failed to authenticate runner"))?
            .ok_or_else(|| unauthorized("invalid_token", "Invalid runner token"))?;

        Ok(RunnerAuth {
            runner_id: row.get("id"),
            runner_name: row.get("name"),
        })
    }
}

fn json_labels(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

/// The build tool checks a runner reported under `toolchain`.
fn runner_toolchain(capabilities: &serde_json::Value) -> Vec<RunnerToolchainCheck> {
    capabilities
        .get("toolchain")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_default()
}

fn row_to_runner(row: &sqlx::sqlite::SqliteRow) -> Runner {
    let caps_str: String = row.get("capabilities");
    let capabilities: serde_json::Value = serde_json::from_str(&caps_str).unwrap_or_default();
    let metrics: Option<RunnerMetrics> = row
        .get::<Option<String>, _>("metrics")
        .and_then(|raw| serde_json::from_str(&raw).ok());

    let toolchain = runner_toolchain(&capabilities);
    Runner {
        id: row.get("id"),
        name: row.get("name"),
        status: row.get("status"),
        capabilities,
        labels: json_labels(&row.get::<String, _>("labels")),
        custom_labels: json_labels(&row.get::<String, _>("custom_labels")),
        disk_pressure: metrics
            .as_ref()
            .and_then(|metrics| runner_disk_pressure(metrics.disk_free_bytes)),
        metrics,
        last_heartbeat_at: row.get("last_heartbeat_at"),
        registered_by: row.get("registered_by"),
        cache_purge_requested_at: row.get("cache_purge_requested_at"),
        max_concurrent_builds: row
            .get::<i64, _>("max_concurrent_builds")
            .clamp(1, i64::from(MAX_RUNNER_CONCURRENT_BUILDS))
            as u32,
        toolchain,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

/// `POST /v1/runners/register` — register a new runner (admin/owner only).
pub async fn register_runner(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<RegisterRunnerRequest>,
) -> ApiResult<RegisterRunnerResponse> {
    check_permission(&state.enforcer, &auth.0.role, "runners", "write").await?;
    let new = NewRunner::check(req)?;
    let mut transaction = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(map_store_error("Failed to register runner"))?;
    let answer = insert_runner(&mut transaction, new, &auth.0.user_id).await?;
    transaction
        .commit()
        .await
        .map_err(map_store_error("Failed to register runner"))?;
    audit_registered(&state.db, &answer.runner, &auth.0.user_id, None).await;
    Ok(Json(answer))
}

/// A runner that asks to be let in, with its name and labels checked.
struct NewRunner {
    name: String,
    capabilities: serde_json::Value,
    custom_labels: Vec<String>,
}

impl NewRunner {
    fn check(req: RegisterRunnerRequest) -> Result<Self, ApiFailure> {
        let name = req.name.trim();
        if name.is_empty() || name.len() > 255 {
            return Err(bad_request(
                "invalid_name",
                "Runner name must be between 1 and 255 characters",
            ));
        }
        Ok(Self {
            name: name.to_string(),
            custom_labels: normalize_runner_labels(&req.labels)
                .map_err(|error| bad_request("invalid_labels", error))?,
            capabilities: req.capabilities,
        })
    }
}

async fn insert_runner(
    connection: &mut SqliteConnection,
    new: NewRunner,
    registered_by: &str,
) -> Result<RegisterRunnerResponse, ApiFailure> {
    let NewRunner {
        name,
        capabilities,
        custom_labels,
    } = new;
    let labels = effective_runner_labels(&capabilities, &custom_labels);

    let token = generate_token();
    let token_hash = hash_token(&token);
    let runner_id = Uuid::new_v4().to_string();
    let now = now_unix();
    let caps_str = serde_json::to_string(&capabilities).unwrap_or_else(|_| "{}".to_string());

    sqlx::query(
        "INSERT INTO runners (id, name, token_hash, status, capabilities, custom_labels, labels, registered_by, created_at, updated_at) \
         VALUES (?1, ?2, ?3, 'offline', ?4, ?5, ?6, ?7, ?8, ?8)",
    )
    .bind(&runner_id)
    .bind(&name)
    .bind(&token_hash)
    .bind(&caps_str)
    .bind(serde_json::to_string(&custom_labels).unwrap_or_else(|_| "[]".to_string()))
    .bind(serde_json::to_string(&labels).unwrap_or_else(|_| "[]".to_string()))
    .bind(registered_by)
    .bind(now)
    .execute(&mut *connection)
    .await
    .map_err(map_store_error("Failed to register runner"))?;
    crate::builds::let_a_mac_decide(connection)
        .await
        .map_err(map_store_error("Failed to update waiting builds"))?;

    let runner = Runner {
        id: runner_id,
        name,
        status: "offline".to_string(),
        toolchain: runner_toolchain(&capabilities),
        capabilities,
        labels,
        custom_labels,
        metrics: None,
        disk_pressure: None,
        last_heartbeat_at: None,
        registered_by: Some(registered_by.to_string()),
        cache_purge_requested_at: None,
        max_concurrent_builds: 1,
        created_at: now,
        updated_at: now,
    };

    Ok(RegisterRunnerResponse { runner, token })
}

async fn audit_registered(
    pool: &SqlitePool,
    runner: &Runner,
    registered_by: &str,
    invite_id: Option<&str>,
) {
    let details = serde_json::json!({
        "runner_id": runner.id,
        "runner_name": runner.name,
        "invite_id": invite_id,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(registered_by),
        "runner_registered",
        "runner",
        Some(&runner.id),
        Some(&details),
    )
    .await;
    info!(runner_id = %runner.id, name = %runner.name, %registered_by, "runner registered");
}

/// How long a join code made in the web app works: long enough to install
/// Oore on the machine first.
const INVITE_TTL_SECS: i64 = 60 * 60;

/// Stores a new join code for one runner and returns it.
pub(crate) async fn create_invite(
    pool: &SqlitePool,
    created_by: &str,
    ttl_secs: i64,
) -> Result<CreateRunnerInviteResponse, sqlx::Error> {
    // Short enough to read in a command. 96 random bits are plenty for a code
    // that works once and for an hour.
    let code = format!("{RUNNER_JOIN_CODE_PREFIX}{}", &generate_token()[..24]);
    let id = Uuid::new_v4().to_string();
    let now = now_unix();
    let expires_at = now + ttl_secs;
    // Codes nobody used say nothing worth keeping.
    sqlx::query("DELETE FROM runner_invites WHERE consumed_at IS NULL AND expires_at < ?1")
        .bind(now)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO runner_invites (id, code_hash, created_by, expires_at, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(&id)
    .bind(hash_token(&code))
    .bind(created_by)
    .bind(expires_at)
    .bind(now)
    .execute(pool)
    .await?;
    crate::store::audit_event(
        pool,
        Some(created_by),
        "runner_invite_created",
        "runner_invite",
        Some(&id),
        None,
    )
    .await;
    Ok(CreateRunnerInviteResponse { code, expires_at })
}

/// `POST /v1/runners/invites` — a code that registers one runner, once.
pub async fn create_runner_invite(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<CreateRunnerInviteResponse> {
    check_permission(&state.enforcer, &auth.0.role, "runners", "write").await?;
    create_invite(&state.db, &auth.0.user_id, INVITE_TTL_SECS)
        .await
        .map(Json)
        .map_err(map_store_error("Failed to create the join code"))
}

/// `POST /v1/runners/join` — register a runner with a join code. The code is
/// the only proof, so nothing else is asked for.
pub async fn join_runner(
    State(state): State<Arc<AppState>>,
    Json(req): Json<JoinRunnerRequest>,
) -> ApiResult<RegisterRunnerResponse> {
    const FAILED: &str = "Failed to register runner";
    let new = NewRunner::check(req.runner)?;
    let mut transaction = state
        .db
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(map_store_error(FAILED))?;
    let now = now_unix();
    // Whoever made the code must still be allowed to add runners.
    let invite: Option<(String, String, String)> = sqlx::query_as(
        "UPDATE runner_invites SET consumed_at = ?1 \
         WHERE code_hash = ?2 AND consumed_at IS NULL AND expires_at >= ?1 \
         RETURNING id, created_by, COALESCE((SELECT role FROM users \
            WHERE users.id = created_by AND status = 'active'), '')",
    )
    .bind(now)
    .bind(hash_token(req.code.trim()))
    .fetch_optional(&mut *transaction)
    .await
    .map_err(map_store_error(FAILED))?;
    let spent = || {
        unauthorized(
            "invalid_join_code",
            "This join code is wrong, has expired or was already used. Make a new one under Settings > Runners",
        )
    };
    let (invite_id, created_by, role) = invite.ok_or_else(spent)?;
    if check_permission(&state.enforcer, &role, "runners", "write")
        .await
        .is_err()
    {
        return Err(spent());
    }
    let answer = insert_runner(&mut transaction, new, &created_by).await?;
    sqlx::query("UPDATE runner_invites SET runner_id = ?1 WHERE id = ?2")
        .bind(&answer.runner.id)
        .bind(&invite_id)
        .execute(&mut *transaction)
        .await
        .map_err(map_store_error(FAILED))?;
    transaction
        .commit()
        .await
        .map_err(map_store_error(FAILED))?;
    audit_registered(&state.db, &answer.runner, &created_by, Some(&invite_id)).await;
    Ok(Json(answer))
}

/// `POST /v1/runners/{runner_id}/heartbeat` — runner reports status.
pub async fn runner_heartbeat(
    State(state): State<Arc<AppState>>,
    Path(runner_id): Path<String>,
    runner_auth: RunnerAuth,
    Json(req): Json<RunnerHeartbeatRequest>,
) -> ApiResult<RunnerHeartbeatResponse> {
    // Prevent cross-runner access
    runner_auth.require(&runner_id)?;

    let _status: RunnerStatus = req.status.parse().map_err(|_| {
        bad_request(
            "invalid_status",
            "Status must be one of: online, offline, busy, draining",
        )
    })?;

    let now = now_unix();
    let has_capabilities = req.capabilities.as_object().is_some_and(|o| !o.is_empty());

    let pool = &state.db;

    let previous =
        sqlx::query("SELECT name, custom_labels, labels, metrics FROM runners WHERE id = ?1")
            .bind(&runner_id)
            .fetch_optional(pool)
            .await
            .map_err(crate::util::map_store_error("Failed to update runner"))?
            .ok_or_else(|| not_found("not_found", "Runner not found"))?;
    let runner_name: String = previous.get("name");
    let previous_pressure = previous
        .get::<Option<String>, _>("metrics")
        .and_then(|raw| serde_json::from_str::<RunnerMetrics>(&raw).ok())
        .and_then(|metrics| runner_disk_pressure(metrics.disk_free_bytes));

    let mut update = QueryBuilder::<Sqlite>::new("UPDATE runners SET status = ");
    update
        .push_bind(&req.status)
        .push(", last_heartbeat_at = ")
        .push_bind(now)
        .push(", updated_at = ")
        .push_bind(now);
    let mut now_a_mac = false;
    // Only overwrite capabilities when the runner sends a non-empty object
    if has_capabilities {
        let custom_labels = json_labels(&previous.get::<String, _>("custom_labels"));
        let labels = effective_runner_labels(&req.capabilities, &custom_labels);
        let is_mac = |labels: &[String]| labels.iter().any(|label| label == "macos");
        now_a_mac = is_mac(&labels) && !is_mac(&json_labels(&previous.get::<String, _>("labels")));
        update
            .push(", capabilities = ")
            .push_bind(
                serde_json::to_string(&req.capabilities).unwrap_or_else(|_| "{}".to_string()),
            )
            .push(", labels = ")
            .push_bind(serde_json::to_string(&labels).unwrap_or_else(|_| "[]".to_string()));
    }
    let mut metrics = req.metrics.map(|metrics| RunnerMetrics {
        collected_at: Some(now),
        ..metrics
    });
    if let Some(current) = &metrics {
        let pressure = runner_disk_pressure(current.disk_free_bytes);
        if pressure != previous_pressure
            && let Err(error) =
                record_disk_pressure(pool, &runner_id, &runner_name, current, pressure).await
        {
            warn!(%error, runner_id = %runner_id, "failed to record runner disk pressure");
            // Without the new metrics, the next heartbeat sees the change again.
            metrics = None;
        }
    }
    if let Some(metrics) = &metrics {
        update
            .push(", metrics = ")
            .push_bind(serde_json::to_string(metrics).unwrap_or_default());
    }
    update.push(" WHERE id = ").push_bind(&runner_id);

    // A Mac's labels and its decision land together, or the next heartbeat
    // would no longer see that it has yet to decide.
    let mut transaction = pool
        .begin()
        .await
        .map_err(crate::util::map_store_error("Failed to update runner"))?;
    let result = update
        .build()
        .execute(&mut *transaction)
        .await
        .map_err(crate::util::map_store_error("Failed to update runner"))?;

    if result.rows_affected() == 0 {
        return Err(not_found("not_found", "Runner not found"));
    }

    // The runner Oore starts itself says what it is only here.
    if now_a_mac {
        crate::builds::let_a_mac_decide(&mut transaction)
            .await
            .map_err(crate::util::map_store_error(
                "Failed to update waiting builds",
            ))?;
    }
    transaction
        .commit()
        .await
        .map_err(crate::util::map_store_error("Failed to update runner"))?;

    // A runner reports the purge request it last completed; clear it unless a
    // newer request arrived since.
    let purged_at = req
        .capabilities
        .pointer("/caches/purged_at")
        .and_then(serde_json::Value::as_i64);
    let cache_purge_requested_at = settle_cache_purge_request(pool, &runner_id, purged_at)
        .await
        .map_err(crate::util::map_store_error("Failed to update runner"))?;

    let max_concurrent_builds: i64 =
        sqlx::query_scalar("SELECT max_concurrent_builds FROM runners WHERE id = ?1")
            .bind(&runner_id)
            .fetch_one(pool)
            .await
            .map_err(crate::util::map_store_error("Failed to update runner"))?;

    Ok(Json(RunnerHeartbeatResponse {
        cache_purge_requested_at,
        max_concurrent_builds: Some(
            max_concurrent_builds.clamp(1, i64::from(MAX_RUNNER_CONCURRENT_BUILDS)) as u32,
        ),
    }))
}

/// Clears a purge request the runner has completed and returns the one still
/// pending, if any.
async fn settle_cache_purge_request(
    pool: &sqlx::SqlitePool,
    runner_id: &str,
    purged_at: Option<i64>,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE runners SET cache_purge_requested_at = CASE \
           WHEN cache_purge_requested_at <= ?1 THEN NULL \
           ELSE cache_purge_requested_at END \
         WHERE id = ?2 RETURNING cache_purge_requested_at",
    )
    .bind(purged_at)
    .bind(runner_id)
    .fetch_one(pool)
    .await
}

/// `POST /v1/runners/{runner_id}/caches/purge` — ask a runner to delete its
/// dependency caches before its next build (admin/owner only).
pub async fn purge_runner_caches(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(runner_id): Path<String>,
) -> ApiResult<UpdateRunnerResponse> {
    check_permission(&state.enforcer, &auth.0.role, "runners", "write").await?;

    let pool = &state.db;
    let now = now_unix();
    let row = sqlx::query(
        "UPDATE runners SET cache_purge_requested_at = ?1, updated_at = ?1 \
         WHERE id = ?2 RETURNING *",
    )
    .bind(now)
    .bind(&runner_id)
    .fetch_optional(pool)
    .await
    .map_err(crate::util::map_store_error(
        "Failed to request cache purge",
    ))?
    .ok_or_else(|| not_found("not_found", "Runner not found"))?;

    let details = serde_json::json!({ "requested_by": auth.0.email }).to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "runner_cache_purge_requested",
        "runner",
        Some(&runner_id),
        Some(&details),
    )
    .await;
    info!(runner_id = %runner_id, requested_by = %auth.0.email, "runner cache purge requested");

    Ok(Json(UpdateRunnerResponse {
        runner: row_to_runner(&row),
    }))
}

/// Open, escalate or resolve the runner's low-disk incident. Called only when
/// the pressure level changes, so steady heartbeats do not bump the incident.
async fn record_disk_pressure(
    pool: &sqlx::SqlitePool,
    runner_id: &str,
    runner_name: &str,
    metrics: &RunnerMetrics,
    pressure: Option<RunnerDiskPressure>,
) -> anyhow::Result<()> {
    let deduplication_key = format!("runner-disk:{runner_id}");
    let Some(pressure) = pressure else {
        return incidents::resolve_incident(pool, &deduplication_key).await;
    };
    let severity = match pressure {
        RunnerDiskPressure::Warning => "warning",
        RunnerDiskPressure::Critical => "critical",
    };
    warn!(
        runner_id,
        disk_free_bytes = metrics.disk_free_bytes,
        severity,
        "runner disk space is low"
    );
    incidents::open_incident(
        pool,
        IncidentInput {
            deduplication_key: &deduplication_key,
            severity,
            reason: "low_disk",
            resource_kind: "runner",
            resource_id: runner_id,
            resource_name: runner_name,
            repair_action: "Free disk space",
            repair_url: "/settings/runners",
            audience_resource: "runners",
            audience_action: "write",
        },
    )
    .await?;
    Ok(())
}

/// SQL condition that holds while `$build`'s pipeline has a free slot under
/// its `concurrency.max_concurrent` limit. A missing, null or zero limit
/// means no limit. Builds claimed by a runner (`scheduled`), `assigned` or
/// `running` take a slot. The status list must stay identical to the partial
/// index `idx_builds_pipeline_active` (migration 077) so SQLite can use it.
macro_rules! pipeline_has_free_slot {
    ($build:literal) => {
        concat!(
            " AND NOT EXISTS ( \
               SELECT 1 FROM pipelines pl \
               WHERE pl.id = ",
            $build,
            ".pipeline_id \
                 AND json_extract(pl.concurrency, '$.max_concurrent') > 0 \
                 AND ( \
                   SELECT COUNT(*) FROM builds active \
                   WHERE active.pipeline_id = pl.id \
                     AND active.status IN ('scheduled', 'assigned', 'running') \
                 ) >= json_extract(pl.concurrency, '$.max_concurrent') \
             ) "
        )
    };
}

/// Atomically linearize a direct-runner claim against the operational pause.
///
/// The initial queue lookup chooses the oldest eligible build. Rechecking the
/// pause, source identity and the pipeline's `max_concurrent` limit in the
/// queued -> scheduled update closes races with an operator change, or with
/// another runner's claim, while a claim request is in flight. The limit is
/// race-safe because the slot COUNT and `SET status = 'scheduled'` run in the
/// same UPDATE statement, and SQLite runs one writer at a time, so two claims
/// cannot both take the last free slot. A build stuck in scheduled (requeued
/// after 60 s) or assigned (requeued when its 300 s lease expires) holds its
/// slot until it is requeued. The build moves on to assigned, bound to the
/// runner and its signing grant, in the same transaction, so an interrupted
/// claim never strands it in scheduled.
pub(crate) async fn claim_eligible_direct_runner_build(
    pool: &sqlx::SqlitePool,
    build_id: &str,
    runner_id: &str,
    actor: &str,
    signing_token_hash: &str,
) -> Result<bool, ApiFailure> {
    let mut tx = pool
        .begin()
        .await
        .map_err(map_store_error("Failed to claim build"))?;
    let now = now_unix();
    let result = sqlx::query(concat!(
        "UPDATE builds SET status = 'scheduled', updated_at = ?1 \
         WHERE id = ?2 AND status = 'queued' \
           AND (approval_state IS NULL OR approval_state != 'pending') ",
        pipeline_has_free_slot!("builds"),
        " AND EXISTS ( \
             SELECT 1 FROM runners runner WHERE runner.id = ?3 \
               AND NOT EXISTS ( \
                 SELECT 1 FROM json_each(builds.config_snapshot, '$.runs_on') required \
                 WHERE required.value NOT IN (SELECT value FROM json_each(runner.labels)) \
               ) \
               AND ( \
                 SELECT COUNT(*) FROM builds held \
                 WHERE held.runner_id = runner.id AND held.status IN ('assigned', 'running') \
               ) < MAX(runner.max_concurrent_builds, 1) \
           ) \
           AND EXISTS ( \
             SELECT 1 FROM projects p \
             JOIN integration_repositories r ON r.id = p.repository_id \
             JOIN integration_installations inst ON inst.id = r.installation_id \
             LEFT JOIN instance_preferences pref ON pref.id = 1 \
             WHERE p.id = builds.project_id \
               AND json_extract(builds.config_snapshot, '$.repository_id') = p.repository_id \
               AND COALESCE(pref.direct_macos_runner_paused, 0) = 0 \
               AND NOT EXISTS ( \
                 SELECT 1 FROM operator_incidents incident \
                 WHERE incident.status = 'open' \
                   AND incident.resource_kind = 'source' \
                   AND incident.resource_id = inst.integration_id \
                   AND incident.reason IN ('expired', 'rejected', 'refresh_failed') \
               ) \
           )",
    ))
    .bind(now)
    .bind(build_id)
    .bind(runner_id)
    .execute(&mut *tx)
    .await
    .map_err(crate::util::map_store_error("Failed to claim build"))?;

    if result.rows_affected() == 0 {
        tx.rollback().await.ok();
        return Ok(false);
    }

    sqlx::query(
        "INSERT INTO build_events \
         (id, build_id, from_status, to_status, actor, reason, created_at) \
         VALUES (?1, ?2, 'queued', 'scheduled', ?3, 'claimed by runner', ?4)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(build_id)
    .bind(actor)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(crate::util::map_store_error("Failed to claim build"))?;

    let assigned = sqlx::query(
        "UPDATE builds SET status = 'assigned', runner_id = ?1, ran_on_runner_id = ?1, signing_token_hash = ?2, updated_at = ?3 \
         WHERE id = ?4 AND status = 'scheduled' AND runner_id IS NULL",
    )
    .bind(runner_id)
    .bind(signing_token_hash)
    .bind(now)
    .bind(build_id)
    .execute(&mut *tx)
    .await
    .map_err(crate::util::map_store_error("Failed to claim build"))?;
    if assigned.rows_affected() != 1 {
        tx.rollback().await.ok();
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO build_events \
         (id, build_id, from_status, to_status, actor, reason, created_at) \
         VALUES (?1, ?2, 'scheduled', 'assigned', ?3, 'assigned to runner', ?4)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(build_id)
    .bind(actor)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(crate::util::map_store_error("Failed to claim build"))?;

    tx.commit()
        .await
        .map_err(crate::util::map_store_error("Failed to claim build"))?;
    Ok(true)
}

async fn fail_credential_blocked_builds(pool: &sqlx::SqlitePool) -> Result<(), ApiFailure> {
    let blocked = sqlx::query(
        "SELECT b.id, incident.repair_url \
         FROM builds b \
         JOIN projects p ON p.id = b.project_id \
         JOIN integration_repositories r ON r.id = p.repository_id \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         JOIN operator_incidents incident \
           ON incident.resource_kind = 'source' \
          AND incident.resource_id = inst.integration_id \
          AND incident.status = 'open' \
          AND incident.reason IN ('expired', 'rejected', 'refresh_failed') \
         WHERE b.status = 'queued' \
           AND json_extract(b.config_snapshot, '$.repository_id') = p.repository_id",
    )
    .fetch_all(pool)
    .await
    .map_err(map_store_error("Failed to check source credentials"))?;

    for row in blocked {
        let build_id: String = row.get("id");
        let repair_url: String = row.get("repair_url");
        let reason = format!("Source credentials require action. Repair: {repair_url}");
        let now = now_unix();
        let mut tx = pool
            .begin()
            .await
            .map_err(crate::util::map_store_error("Failed to fail build"))?;
        let result = sqlx::query(
            "UPDATE builds SET status = 'failed', finished_at = ?1, updated_at = ?1 \
             WHERE id = ?2 AND status = 'queued'",
        )
        .bind(now)
        .bind(&build_id)
        .execute(&mut *tx)
        .await
        .map_err(crate::util::map_store_error("Failed to fail build"))?;
        if result.rows_affected() == 1 {
            sqlx::query(
                "INSERT INTO build_events \
                 (id, build_id, from_status, to_status, actor, reason, created_at) \
                 VALUES (?1, ?2, 'queued', 'failed', 'system:credential-preflight', ?3, ?4)",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&build_id)
            .bind(&reason)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(crate::util::map_store_error("Failed to fail build"))?;
        }
        tx.commit()
            .await
            .map_err(crate::util::map_store_error("Failed to fail build"))?;
    }
    Ok(())
}

const NEXT_ELIGIBLE_BUILD_SQL: &str = concat!(
    "SELECT b.* FROM builds b \
     JOIN projects p ON p.id = b.project_id \
     JOIN integration_repositories r ON r.id = p.repository_id \
     JOIN integration_installations inst ON inst.id = r.installation_id \
     JOIN runners runner ON runner.id = ?1 \
     LEFT JOIN instance_preferences pref ON pref.id = 1 \
     WHERE b.status = 'queued' \
       AND (b.approval_state IS NULL OR b.approval_state != 'pending') ",
    pipeline_has_free_slot!("b"),
    " AND NOT EXISTS ( \
         SELECT 1 FROM json_each(b.config_snapshot, '$.runs_on') required \
         WHERE required.value NOT IN (SELECT value FROM json_each(runner.labels)) \
       ) \
       AND json_extract(b.config_snapshot, '$.repository_id') = p.repository_id \
       AND COALESCE(pref.direct_macos_runner_paused, 0) = 0 \
       AND ( \
         SELECT COUNT(*) FROM builds held \
         WHERE held.runner_id = runner.id AND held.status IN ('assigned', 'running') \
       ) < MAX(runner.max_concurrent_builds, 1) \
       AND NOT EXISTS ( \
         SELECT 1 FROM operator_incidents incident \
         WHERE incident.status = 'open' \
           AND incident.resource_kind = 'source' \
           AND incident.resource_id = inst.integration_id \
           AND incident.reason IN ('expired', 'rejected', 'refresh_failed') \
       ) \
       AND b.id NOT IN (SELECT value FROM json_each(?2)) \
     ORDER BY b.queued_at ASC, b.id ASC LIMIT 1",
);

/// The oldest queued build this runner may take.
///
/// A missing repository remains ineligible. Missing preferences means the
/// ordinary running state. Filtering before ordering prevents blocked work,
/// work that needs labels this runner lacks, and work from a pipeline already
/// at its `max_concurrent` limit, from starving later eligible builds. A
/// pipeline with no limit runs as many builds as the runners have slots. A
/// runner already running `max_concurrent_builds` builds gets none. Nor does it
/// get a build in `active`: one it holds went back to the queue while it could
/// not reach the backend, and it would run that build twice.
async fn next_eligible_build(
    pool: &sqlx::SqlitePool,
    runner_id: &str,
    active: &[String],
) -> sqlx::Result<Option<sqlx::sqlite::SqliteRow>> {
    sqlx::query(NEXT_ELIGIBLE_BUILD_SQL)
        .bind(runner_id)
        .bind(serde_json::json!(active).to_string())
        .fetch_optional(pool)
        .await
}

/// Ends the builds a runner still holds once it can no longer be running
/// them: an assigned build goes back to the queue, a running one fails with
/// `reason`. Returns the IDs of the builds it failed.
pub(crate) async fn release_runner_builds(
    pool: &sqlx::SqlitePool,
    scheduler: &crate::scheduler::Scheduler,
    runner_id: &str,
    reason: &str,
) -> sqlx::Result<Vec<String>> {
    release_runner_builds_except(pool, scheduler, runner_id, &[], reason).await
}

/// [`release_runner_builds`], except for the builds in `active`, which the
/// runner says it is still running.
pub(crate) async fn release_runner_builds_except(
    pool: &sqlx::SqlitePool,
    scheduler: &crate::scheduler::Scheduler,
    runner_id: &str,
    active: &[String],
    reason: &str,
) -> sqlx::Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT id, status, runner_id, signing_token_hash FROM builds \
         WHERE runner_id = ?1 AND status IN ('assigned', 'running')",
    )
    .bind(runner_id)
    .fetch_all(pool)
    .await?;

    let mut failed = Vec::new();
    for row in rows {
        let build_id: String = row.get("id");
        if active.contains(&build_id) {
            continue;
        }
        let from_status: String = row.get("status");
        let target = if from_status == "running" {
            BuildStatus::Failed
        } else {
            BuildStatus::Queued
        };
        let claim = BuildClaim::from_row(&row);
        match transition_build_with_results(
            pool,
            &build_id,
            Some(&claim),
            target,
            Some("system"),
            Some(reason),
            None,
        )
        .await
        {
            Ok(_) => {
                info!(build_id = %build_id, runner_id = %runner_id, to = %target, reason, "released build held by runner");
                if target == BuildStatus::Failed {
                    scheduler.publish_event(crate::scheduler::BuildStateEvent {
                        build_id: build_id.clone(),
                        to_status: target.to_string(),
                        timestamp: now_unix(),
                    });
                    failed.push(build_id);
                }
            }
            // The runner reported, or someone canceled, in the meantime.
            Err(e) => {
                warn!(build_id = %build_id, runner_id = %runner_id, error = ?e, "could not release build held by runner");
            }
        }
    }
    Ok(failed)
}

/// Longest an empty claim is held open. Keep it well under proxy timeouts.
const MAX_CLAIM_HOLD: Duration = Duration::from_secs(10);

/// How long the runner of a held claim has to say that the build started, which
/// it does as soon as it has the answer. One that lost power or network while
/// it waited cannot be told apart until then.
const CLAIM_CONFIRM_WINDOW: Duration = Duration::from_secs(15);

/// Wakes held claims to look at the queue again.
static CLAIM_WAKE: Notify = Notify::const_new();
/// Runners look for a build one at a time, so a build that wakes all of them
/// is claimed once and the others only read.
static CLAIM_TURN: Mutex<()> = Mutex::const_new(());

/// Call after committing a change that may let a runner claim a build: one
/// was queued or approved, or one ended and freed its pipeline's slot. A
/// change that does not call this is seen by each runner's next claim.
pub(crate) fn wake_held_claims() {
    CLAIM_WAKE.notify_waiters();
}

/// How long the runner lets an empty claim wait for a build, from
/// `Prefer: wait=<seconds>` (RFC 7240). Older runners do not send it and get
/// their answer at once.
fn claim_hold(headers: &HeaderMap) -> Duration {
    headers
        .get("prefer")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .split(',')
                .find_map(|preference| preference.trim().strip_prefix("wait="))
        })
        .and_then(|seconds| seconds.parse().ok())
        .map_or(Duration::ZERO, Duration::from_secs)
        .min(MAX_CLAIM_HOLD)
}

/// `POST /v1/runners/{runner_id}/claim` — runner claims next available build.
/// With nothing to claim, the answer waits as long as the runner prefers.
pub async fn claim_job(
    State(state): State<Arc<AppState>>,
    Path(runner_id): Path<String>,
    runner_auth: RunnerAuth,
    headers: HeaderMap,
    Json(req): Json<ClaimJobRequest>,
) -> ApiResult<ClaimJobResponse> {
    runner_auth.require(&runner_id)?;
    if req.protocol_version != RUNNER_PROTOCOL_VERSION {
        return Err(conflict(
            "runner_protocol_mismatch",
            format!(
                "Runner protocol {} is unsupported; expected {}",
                req.protocol_version, RUNNER_PROTOCOL_VERSION
            ),
        ));
    }

    let pool = &state.db;

    // A runner names the builds it is still running when it claims, so any
    // other build still bound to it was lost, for example to a crash or
    // restart. Older runners name none, since they claim only when idle.
    release_runner_builds_except(
        pool,
        &state.scheduler,
        &runner_id,
        &req.active_build_ids,
        "The runner restarted or moved on without reporting this build's result",
    )
    .await
    .map_err(crate::util::map_store_error("Failed to claim build"))?;

    fail_credential_blocked_builds(pool).await?;

    // The wait holds no database connection and no turn.
    let hold = claim_hold(&headers);
    let deadline = Instant::now() + hold;
    loop {
        // Listen before looking, so a build queued in between still wakes it.
        let mut wake = pin!(CLAIM_WAKE.notified());
        wake.as_mut().enable();
        let job = {
            let _turn = CLAIM_TURN.lock().await;
            // A claim can wait a while: the runner may have been taken away
            // since it signed in.
            let still_in: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM runners WHERE id = ?1 AND token_hash = ?2)",
            )
            .bind(&runner_id)
            .bind(crate::util::extract_bearer(&headers).map(hash_token))
            .fetch_one(pool)
            .await
            .map_err(crate::util::map_store_error("Failed to claim build"))?;
            if !still_in {
                return Err(unauthorized("invalid_token", "Invalid runner token"));
            }
            // Builds this runner cannot take must not stop it.
            if let Err(error) = crate::builds::settle_waiting_builds(pool, &runner_id).await {
                warn!(%error, runner_id, "could not look for builds that wait for a Mac");
            }
            claim_next_build(pool, &runner_id, &req.active_build_ids).await?
        };
        if let Some(job) = job.as_ref().filter(|_| !hold.is_zero()) {
            let (pool, build_id) = (pool.clone(), job.build_id.clone());
            let signing_token_hash = hash_token(&job.signing_token);
            tokio::spawn(async move {
                tokio::time::sleep(CLAIM_CONFIRM_WINDOW).await;
                requeue_unconfirmed_claim(&pool, &build_id, &signing_token_hash).await;
            });
        }
        if job.is_some()
            || Instant::now() >= deadline
            || tokio::time::timeout_at(deadline, wake).await.is_err()
        {
            return Ok(Json(ClaimJobResponse { job }));
        }
    }
}

/// Puts a build back in the queue if the runner that claimed it with this
/// signing grant has not said that it started.
async fn requeue_unconfirmed_claim(
    pool: &sqlx::SqlitePool,
    build_id: &str,
    signing_token_hash: &str,
) {
    let claimed = sqlx::query(
        "SELECT runner_id, signing_token_hash FROM builds \
         WHERE id = ?1 AND status = 'assigned' AND signing_token_hash = ?2",
    )
    .bind(build_id)
    .bind(signing_token_hash)
    .fetch_optional(pool)
    .await;
    // The lease monitor requeues it later if this fails.
    let Ok(Some(row)) = claimed else { return };
    let requeued = transition_build_with_results(
        pool,
        build_id,
        Some(&BuildClaim::from_row(&row)),
        BuildStatus::Queued,
        Some("system"),
        Some("the runner did not confirm the build"),
        None,
    )
    .await;
    match requeued {
        Ok(_) => info!(build_id, "requeued a build its runner did not confirm"),
        Err(e) => warn!(build_id, error = ?e, "could not requeue an unconfirmed build"),
    }
}

/// Assigns the oldest build the runner may take, if there is one.
async fn claim_next_build(
    pool: &sqlx::SqlitePool,
    runner_id: &str,
    active: &[String],
) -> Result<Option<ClaimedJob>, ApiFailure> {
    let Some(build_row) = next_eligible_build(pool, runner_id, active)
        .await
        .map_err(map_store_error("Failed to query builds"))?
    else {
        return Ok(None);
    };

    let build_id: String = build_row.get("id");
    let project_id: String = build_row.get("project_id");
    let pipeline_id: String = build_row.get("pipeline_id");
    let build_number: i64 = build_row.get("build_number");
    let config_snapshot_str: String = build_row.get("config_snapshot");
    let mut config_snapshot: serde_json::Value =
        serde_json::from_str(&config_snapshot_str).unwrap_or_default();
    let commit_sha: Option<String> = build_row.get("commit_sha");
    let branch: Option<String> = build_row.get("branch");

    let source_row = sqlx::query(
        "SELECT i.provider, r.full_name \
         FROM builds b \
         JOIN integration_repositories r \
           ON r.id = json_extract(b.config_snapshot, '$.repository_id') \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         JOIN integrations i ON i.id = inst.integration_id \
         WHERE b.id = ?1",
    )
    .bind(&build_id)
    .fetch_optional(pool)
    .await
    .map_err(crate::util::map_store_error("Failed to resolve checkout"))?;
    if let Some(source) = source_row
        && source.get::<String, _>("provider") == "gitlab"
        && let Some(snapshot) = config_snapshot.as_object_mut()
    {
        let full_name: String = source.get("full_name");
        let encoded_name = full_name
            .split('/')
            .map(|part| urlencoding::encode(part).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        snapshot.insert(
            "checkout_proxy_path".to_string(),
            format!("/v1/runners/{runner_id}/jobs/{build_id}/gitlab/{encoded_name}.git").into(),
        );
    }

    // The runner checks a repository file's `runs_on` against these, since the
    // scheduler only sees the pipeline's.
    let runner_labels: Option<String> =
        sqlx::query_scalar("SELECT labels FROM runners WHERE id = ?1")
            .bind(runner_id)
            .fetch_optional(pool)
            .await
            .map_err(crate::util::map_store_error("Failed to claim build"))?;
    if let Some(snapshot) = config_snapshot.as_object_mut() {
        snapshot.insert(
            "runner_labels".to_string(),
            json_labels(runner_labels.as_deref().unwrap_or("[]")).into(),
        );
    }

    let retry_steps = crate::step_retry::retry_steps_from_snapshot(&config_snapshot);
    let actor_str = format!("runner:{runner_id}");

    // Bind an unguessable signing grant to this active assignment. The raw
    // capability is returned once to the trusted runner parent and never
    // persisted or exposed to repository-controlled child processes.
    let signing_token = generate_token();
    let signing_token_hash = hash_token(&signing_token);

    // Atomically take the build from queued to assigned while rechecking the
    // policy gates. A successful update is the linearization point for drain
    // behavior.
    if !claim_eligible_direct_runner_build(
        pool,
        &build_id,
        runner_id,
        &actor_str,
        &signing_token_hash,
    )
    .await?
    {
        return Ok(None);
    }

    let now = now_unix();
    let lease_expires_at = now + 300; // 5 minutes

    info!(
        build_id = %build_id,
        runner_id = %runner_id,
        build_number = build_number,
        "build claimed by runner"
    );

    Ok(Some(ClaimedJob {
        build_id,
        project_id,
        pipeline_id,
        build_number,
        config_snapshot,
        commit_sha,
        branch,
        lease_expires_at,
        signing_token,
        retry_steps,
    }))
}

/// `POST /v1/runners/{runner_id}/jobs/{job_id}/status` — runner reports job status.
pub async fn update_job_status(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id)): Path<(String, String)>,
    runner_auth: RunnerAuth,
    Json(req): Json<UpdateJobStatusRequest>,
) -> ApiResult<BuildDetailResponse> {
    runner_auth.require(&runner_id)?;

    let pool = &state.db;

    let build_row = sqlx::query("SELECT runner_id, signing_token_hash FROM builds WHERE id = ?1")
        .bind(&job_id)
        .fetch_optional(pool)
        .await
        .map_err(map_store_error("Failed to fetch build"))?
        .ok_or_else(|| not_found("not_found", "Build not found"))?;

    let claim = BuildClaim::from_row(&build_row);
    if !claim.is_held_by(&runner_id) {
        return Err(forbidden(
            "runner_mismatch",
            "This build is not assigned to your runner",
        ));
    }

    let target_status: BuildStatus = req.status.parse().map_err(|_| {
        bad_request(
            "invalid_status",
            format!("Unknown build status: {}", req.status),
        )
    })?;

    // Runners can only set: Running, Succeeded, Failed
    if !matches!(
        target_status,
        BuildStatus::Running | BuildStatus::Succeeded | BuildStatus::Failed
    ) {
        return Err(bad_request(
            "invalid_runner_status",
            format!(
                "Runners can only set status to running, succeeded, or failed (got: {})",
                req.status
            ),
        ));
    }

    let actor_str = format!("runner:{runner_id}");
    let reason = req
        .error_message
        .as_deref()
        .unwrap_or("status update from runner");

    // The status change and the runner's results commit together, so a
    // failed write never leaves a terminal build without its step results.
    let steps_json = (!req.steps.is_empty())
        .then(|| serde_json::to_string(&req.steps).unwrap_or_else(|_| "[]".to_string()));
    let budgets_json = req.size_budgets.as_ref().map(|budgets| {
        let budgets = checked_file_size_budgets(&job_id, budgets);
        serde_json::to_string(&budgets).unwrap_or_else(|_| "[]".to_string())
    });
    let results = (!req.steps.is_empty() || req.exit_code.is_some() || budgets_json.is_some())
        .then_some(RunnerResults {
            step_results: steps_json.as_deref(),
            exit_code: req.exit_code,
            file_size_budgets: budgets_json.as_deref(),
        });
    let build = transition_build_with_results(
        pool,
        &job_id,
        Some(&claim),
        target_status,
        Some(&actor_str),
        Some(reason),
        results,
    )
    .await?;

    let events = fetch_build_events(pool, &job_id).await?;

    // Publish event for notification dispatch on terminal statuses
    if target_status.is_terminal() {
        state
            .scheduler
            .publish_event(crate::scheduler::BuildStateEvent {
                build_id: job_id.clone(),
                to_status: target_status.to_string(),
                timestamp: crate::util::now_unix(),
            });
    }

    info!(
        build_id = %job_id,
        runner_id = %runner_id,
        new_status = %req.status,
        "runner updated job status"
    );

    Ok(Json(BuildDetailResponse {
        build,
        events,
        retryable_steps: Vec::new(),
        destinations: Vec::new(),
        queue: None,
        retention: None,
        release_notes: None,
        retries: Vec::new(),
    }))
}

/// Longest commit title or author name stored; longer values are cut.
const BUILD_IDENTITY_TEXT_LIMIT: usize = 200;

fn identity_text(value: Option<&str>) -> Option<String> {
    let value = value?.lines().next()?.trim();
    if value.is_empty() {
        return None;
    }
    Some(value.chars().take(BUILD_IDENTITY_TEXT_LIMIT).collect())
}

/// Stores what the runner reported, on a build still assigned to it. A
/// value it left out keeps what the build has. Returns false when the build
/// is not the runner's.
async fn store_build_identity(
    pool: &sqlx::SqlitePool,
    build_id: &str,
    runner_id: &str,
    identity: &ReportBuildIdentityRequest,
) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE builds SET \
             commit_title = COALESCE(?1, commit_title), \
             commit_author = COALESCE(?2, commit_author), \
             version_name = COALESCE(?3, version_name), \
             version_code = COALESCE(?4, version_code), \
             updated_at = ?5 \
         WHERE id = ?6 AND runner_id = ?7",
    )
    .bind(identity_text(identity.commit_title.as_deref()))
    .bind(identity_text(identity.commit_author.as_deref()))
    .bind(identity_text(identity.version_name.as_deref()))
    .bind(identity.version_code.filter(|code| *code > 0))
    .bind(crate::util::now_unix())
    .bind(build_id)
    .bind(runner_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(updated > 0)
}

/// `POST /v1/runners/{runner_id}/jobs/{job_id}/identity` — the runner
/// reports the commit title and author and the app version after checkout.
pub async fn report_build_identity(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id)): Path<(String, String)>,
    runner_auth: RunnerAuth,
    Json(req): Json<ReportBuildIdentityRequest>,
) -> Result<StatusCode, ApiFailure> {
    runner_auth.require(&runner_id)?;
    let updated = store_build_identity(&state.db, &job_id, &runner_id, &req)
        .await
        .map_err(crate::util::map_store_error(
            "Failed to store build identity",
        ))?;
    if !updated {
        return Err(forbidden(
            "runner_mismatch",
            "This build is not assigned to your runner",
        ));
    }
    // Notes and the build's changes may need the source provider, so they
    // never hold up the runner.
    tokio::spawn(crate::version_notes::after_identity(
        state.clone(),
        crate::version_notes::ReportedIdentity {
            build_id: job_id,
            release_notes: req.release_notes,
        },
    ));
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/runners/{runner_id}/jobs/{job_id}` — check build status (for runner cancellation polling).
pub async fn get_job_status(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id)): Path<(String, String)>,
    runner_auth: RunnerAuth,
) -> ApiResult<JobStatusResponse> {
    runner_auth.require(&runner_id)?;

    let pool = &state.db;

    let AssignedBuild { status, .. } = require_assigned_build(pool, &runner_id, &job_id).await?;
    Ok(Json(JobStatusResponse { status }))
}

/// `GET /v1/runners/{runner_id}` — get a single runner (admin/owner only).
pub async fn get_runner(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(runner_id): Path<String>,
) -> ApiResult<UpdateRunnerResponse> {
    check_permission(&state.enforcer, &auth.0.role, "runners", "read").await?;

    let pool = &state.db;

    let row = sqlx::query("SELECT * FROM runners WHERE id = ?1")
        .bind(&runner_id)
        .fetch_optional(pool)
        .await
        .map_err(crate::util::map_store_error("Failed to fetch runner"))?
        .ok_or_else(|| not_found("not_found", "Runner not found"))?;

    Ok(Json(UpdateRunnerResponse {
        runner: row_to_runner(&row),
    }))
}

#[derive(Debug, Deserialize)]
pub struct ListRunnersQuery {
    pub q: Option<String>,
    pub sort: Option<String>,
    pub direction: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// `GET /v1/runners` — list runners (admin/owner only).
pub async fn list_runners(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<ListRunnersQuery>,
) -> ApiResult<ListRunnersResponse> {
    check_permission(&state.enforcer, &auth.0.role, "runners", "read").await?;

    let pool = &state.db;

    let limit = params.limit.unwrap_or(20).clamp(1, 100);
    let offset = params.offset.unwrap_or(0).max(0);
    let search = params.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let order = match params.sort.as_deref() {
        Some("name") => "name",
        Some("status") => "status",
        Some("last_heartbeat_at") => "last_heartbeat_at",
        _ => "created_at",
    };
    let direction = if params.direction.as_deref() == Some("asc") {
        "ASC"
    } else {
        "DESC"
    };

    let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM runners");
    if let Some(search) = search {
        count
            .push(" WHERE lower(name || ' ' || id || ' ' || status || ' ' || COALESCE(registered_by, 'embedded') || ' ' || capabilities || ' ' || labels) LIKE ")
            .push_bind(crate::util::like_contains(&search.to_lowercase())).push(" ESCAPE '\\'");
    }
    let total: i64 = count
        .build_query_scalar()
        .fetch_one(pool)
        .await
        .map_err(map_store_error("Failed to list runners"))?;
    let online_total: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM runners WHERE status IN ('online', 'busy')")
            .fetch_one(pool)
            .await
            .map_err(map_store_error("Failed to list runners"))?;

    let mut query = QueryBuilder::<Sqlite>::new("SELECT * FROM runners");
    if let Some(search) = search {
        query
            .push(" WHERE lower(name || ' ' || id || ' ' || status || ' ' || COALESCE(registered_by, 'embedded') || ' ' || capabilities || ' ' || labels) LIKE ")
            .push_bind(crate::util::like_contains(&search.to_lowercase())).push(" ESCAPE '\\'");
    }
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
        .map_err(map_store_error("Failed to list runners"))?;

    let runners = rows.iter().map(row_to_runner).collect();

    let queue = sqlx::query(
        "SELECT COUNT(*) AS queued_total, \
                COALESCE(SUM(NOT EXISTS ( \
                  SELECT 1 FROM runners runner \
                  WHERE runner.status IN ('online', 'busy') \
                    AND NOT EXISTS ( \
                      SELECT 1 FROM json_each(b.config_snapshot, '$.runs_on') required \
                      WHERE required.value NOT IN (SELECT value FROM json_each(runner.labels)) \
                    ) \
                )), 0) AS unmatched_queued_total \
         FROM builds b WHERE b.status = 'queued' \
           AND (b.approval_state IS NULL OR b.approval_state != 'pending')",
    )
    .fetch_one(pool)
    .await
    .map_err(map_store_error("Failed to list runners"))?;

    Ok(Json(ListRunnersResponse {
        runners,
        total,
        online_total,
        queued_total: queue.get("queued_total"),
        unmatched_queued_total: queue.get("unmatched_queued_total"),
    }))
}

/// `PATCH /v1/runners/{runner_id}` — rename a runner or set its labels (admin/owner only).
pub async fn update_runner(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(runner_id): Path<String>,
    Json(req): Json<UpdateRunnerRequest>,
) -> ApiResult<UpdateRunnerResponse> {
    check_permission(&state.enforcer, &auth.0.role, "runners", "write").await?;

    let name = req.name.as_deref().map(str::trim);
    if name.is_none() && req.custom_labels.is_none() && req.max_concurrent_builds.is_none() {
        return Err(bad_request(
            "invalid_input",
            "Provide a runner name, custom labels or a concurrent build limit",
        ));
    }
    if req
        .max_concurrent_builds
        .is_some_and(|max| !(1..=MAX_RUNNER_CONCURRENT_BUILDS).contains(&max))
    {
        return Err(bad_request(
            "invalid_max_concurrent_builds",
            format!("Concurrent builds must be between 1 and {MAX_RUNNER_CONCURRENT_BUILDS}"),
        ));
    }
    if name.is_some_and(|name| name.is_empty() || name.len() > 255) {
        return Err(bad_request(
            "invalid_name",
            "Runner name must be between 1 and 255 characters",
        ));
    }
    let custom_labels = req
        .custom_labels
        .as_deref()
        .map(normalize_runner_labels)
        .transpose()
        .map_err(|error| bad_request("invalid_labels", error))?;

    let now = now_unix();
    let pool = &state.db;

    let existing = sqlx::query(
        "SELECT name, registered_by, capabilities, custom_labels, max_concurrent_builds \
         FROM runners WHERE id = ?1",
    )
    .bind(&runner_id)
    .fetch_optional(pool)
    .await
    .map_err(crate::util::map_store_error("Failed to fetch runner"))?
    .ok_or_else(|| not_found("not_found", "Runner not found"))?;

    let previous_name: String = existing.get("name");
    let registered_by: Option<String> = existing.get("registered_by");

    if let Some(name) = name
        && previous_name != name
    {
        // Labels are scheduling policy, not identity, so managed runners keep
        // them editable; only the name is owned by the daemon.
        if registered_by.is_none() {
            return Err(conflict(
                "managed_runner_locked",
                "Managed runner name cannot be changed",
            ));
        }

        sqlx::query("UPDATE runners SET name = ?1, updated_at = ?2 WHERE id = ?3")
            .bind(name)
            .bind(now)
            .bind(&runner_id)
            .execute(pool)
            .await
            .map_err(crate::util::map_store_error("Failed to update runner"))?;

        let details = serde_json::json!({
            "previous_name": previous_name,
            "new_name": name,
            "updated_by": auth.0.email,
        })
        .to_string();
        crate::store::audit_event(
            pool,
            Some(&auth.0.user_id),
            "runner_renamed",
            "runner",
            Some(&runner_id),
            Some(&details),
        )
        .await;

        info!(
            runner_id = %runner_id,
            previous_name = %previous_name,
            new_name = %name,
            updated_by = %auth.0.email,
            "runner renamed"
        );
    }

    let previous_labels = json_labels(&existing.get::<String, _>("custom_labels"));
    if let Some(custom_labels) = custom_labels
        && custom_labels != previous_labels
    {
        let capabilities: serde_json::Value =
            serde_json::from_str(&existing.get::<String, _>("capabilities")).unwrap_or_default();
        let labels = effective_runner_labels(&capabilities, &custom_labels);
        sqlx::query(
            "UPDATE runners SET custom_labels = ?1, labels = ?2, updated_at = ?3 WHERE id = ?4",
        )
        .bind(serde_json::to_string(&custom_labels).unwrap_or_else(|_| "[]".to_string()))
        .bind(serde_json::to_string(&labels).unwrap_or_else(|_| "[]".to_string()))
        .bind(now)
        .bind(&runner_id)
        .execute(pool)
        .await
        .map_err(crate::util::map_store_error("Failed to update runner"))?;

        let details = serde_json::json!({
            "previous_labels": previous_labels,
            "new_labels": custom_labels,
            "updated_by": auth.0.email,
        })
        .to_string();
        crate::store::audit_event(
            pool,
            Some(&auth.0.user_id),
            "runner_labels_updated",
            "runner",
            Some(&runner_id),
            Some(&details),
        )
        .await;
    }

    let previous_max: i64 = existing.get("max_concurrent_builds");
    if let Some(max) = req.max_concurrent_builds
        && i64::from(max) != previous_max
    {
        sqlx::query("UPDATE runners SET max_concurrent_builds = ?1, updated_at = ?2 WHERE id = ?3")
            .bind(i64::from(max))
            .bind(now)
            .bind(&runner_id)
            .execute(pool)
            .await
            .map_err(crate::util::map_store_error("Failed to update runner"))?;

        let details = serde_json::json!({
            "previous_max_concurrent_builds": previous_max,
            "new_max_concurrent_builds": max,
            "updated_by": auth.0.email,
        })
        .to_string();
        crate::store::audit_event(
            pool,
            Some(&auth.0.user_id),
            "runner_concurrency_updated",
            "runner",
            Some(&runner_id),
            Some(&details),
        )
        .await;
    }

    let row = sqlx::query("SELECT * FROM runners WHERE id = ?1")
        .bind(&runner_id)
        .fetch_one(pool)
        .await
        .map_err(crate::util::map_store_error("Failed to load runner"))?;

    Ok(Json(UpdateRunnerResponse {
        runner: row_to_runner(&row),
    }))
}

/// `DELETE /v1/runners/{runner_id}` — delete an unused user-registered runner.
pub async fn delete_runner(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(runner_id): Path<String>,
) -> Result<StatusCode, ApiFailure> {
    check_permission(&state.enforcer, &auth.0.role, "runners", "delete").await?;

    let pool = &state.db;
    let mut transaction = pool
        .begin()
        .await
        .map_err(crate::util::map_store_error("Failed to delete runner"))?;
    let runner_actor = format!("runner:{runner_id}");
    let deleted = sqlx::query(
        "DELETE FROM runners \
         WHERE id = ?1 \
           AND registered_by IS NOT NULL \
           AND NOT EXISTS (SELECT 1 FROM builds WHERE runner_id = ?1) \
           AND NOT EXISTS ( \
             SELECT 1 FROM build_events WHERE actor = ?2 \
           )",
    )
    .bind(&runner_id)
    .bind(&runner_actor)
    .execute(&mut *transaction)
    .await
    .map_err(crate::util::map_store_error("Failed to delete runner"))?;

    if deleted.rows_affected() == 0 {
        let existing = sqlx::query(
            "SELECT registered_by, \
                    EXISTS (SELECT 1 FROM builds WHERE runner_id = ?1) \
                      OR EXISTS (SELECT 1 FROM build_events WHERE actor = ?2) AS has_builds \
             FROM runners WHERE id = ?1",
        )
        .bind(&runner_id)
        .bind(&runner_actor)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(crate::util::map_store_error("Failed to delete runner"))?;
        transaction.rollback().await.ok();

        let Some(existing) = existing else {
            return Err(not_found("not_found", "Runner not found"));
        };
        let registered_by: Option<String> = existing.get("registered_by");
        if registered_by.is_none() {
            return Err(conflict(
                "managed_runner_locked",
                "Managed runners cannot be deleted through this endpoint",
            ));
        }
        let has_builds: bool = existing.get("has_builds");
        if has_builds {
            // Its builds keep the row, but taking a runner away must end its
            // access: the token stops working, and it can claim nothing more.
            sqlx::query(
                "UPDATE runners SET token_hash = ?2, status = 'offline', updated_at = ?3 WHERE id = ?1",
            )
            .bind(&runner_id)
            .bind(format!("revoked:{}", Uuid::new_v4()))
            .bind(now_unix())
            .execute(pool)
            .await
            .map_err(crate::util::map_store_error("Failed to revoke the runner's token"))?;
            sqlx::query(
                "INSERT INTO audit_logs \
                 (actor_id, action, resource_type, resource_id, details, created_at, token_id, token_name) \
                 VALUES (?1, 'runner_token_revoked', 'runner', ?2, '{}', ?3, ?4, ?5)",
            )
            .bind(&auth.0.user_id)
            .bind(&runner_id)
            .bind(now_unix())
            .bind(auth.0.token_id())
            .bind(auth.0.token_name())
            .execute(pool)
            .await
            .map_err(crate::util::map_store_error("Failed to revoke the runner's token"))?;
            return Err(conflict(
                "runner_has_builds",
                "Runners with builds cannot be deleted. Its token was revoked, so it can no longer connect",
            ));
        }
        return Err(conflict(
            "runner_delete_conflict",
            "Runner state changed before it could be deleted",
        ));
    }

    let details = serde_json::json!({
        "deleted_by": auth.0.email,
    })
    .to_string();
    sqlx::query(
        "INSERT INTO audit_logs \
         (actor_id, action, resource_type, resource_id, details, created_at, token_id, token_name) \
         VALUES (?1, 'runner_deleted', 'runner', ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(&auth.0.user_id)
    .bind(&runner_id)
    .bind(&details)
    .bind(now_unix())
    .bind(auth.0.token_id())
    .bind(auth.0.token_name())
    .execute(&mut *transaction)
    .await
    .map_err(crate::util::map_store_error("Failed to delete runner"))?;
    transaction
        .commit()
        .await
        .map_err(crate::util::map_store_error("Failed to delete runner"))?;

    if let Err(error) = incidents::resolve_incident(pool, &format!("runner-disk:{runner_id}")).await
    {
        warn!(%error, runner_id = %runner_id, "failed to resolve deleted runner's disk incident");
    }

    info!(
        runner_id = %runner_id,
        deleted_by = %auth.0.email,
        "runner deleted"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Longest `source` kept for a runner-sent budget.
const MAX_BUDGET_SOURCE_CHARS: usize = 128;

/// The runner-sent `.oore.yaml` budgets worth keeping: valid ones, at most one
/// per platform, with a short single-line `source`. The runner validated the
/// file already; this guards the snapshot against a runner that did not.
fn checked_file_size_budgets(
    build_id: &str,
    budgets: &[oore_contract::TargetSizeBudget],
) -> Vec<oore_contract::TargetSizeBudget> {
    let mut kept: Vec<oore_contract::TargetSizeBudget> = Vec::new();
    for budget in budgets {
        let source: String = budget
            .source
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_BUDGET_SOURCE_CHARS)
            .collect();
        // The check's Budget column shows the source; never leave it empty.
        let source = if source.trim().is_empty() {
            ".oore.yaml".to_string()
        } else {
            source
        };
        let errors = budget.budget.validate_at(&source);
        if !errors.is_empty() {
            warn!(build_id, errors = %errors.join("; "), "dropped an invalid size budget the runner sent");
            continue;
        }
        if kept.iter().any(|seen| seen.platform == budget.platform) {
            warn!(build_id, source = %source, "dropped a second size budget for one platform");
            continue;
        }
        kept.push(oore_contract::TargetSizeBudget {
            platform: budget.platform.clone(),
            source,
            budget: budget.budget.clone(),
        });
    }
    kept
}

#[cfg(test)]
mod access_tests;
#[cfg(test)]
mod held_claim_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::transition_build;

    const GIB: u64 = 1024 * 1024 * 1024;

    async fn pool() -> sqlx::SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'owner@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO integrations (id, provider, auth_mode, created_by, created_at, updated_at) \
             VALUES ('i1', 'github', 'github_app', 'u1', 0, 0)",
            "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
             VALUES ('inst1', 'i1', '1', 'acme', 0, 0)",
            "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) \
             VALUES ('repo1', 'inst1', '1', 'acme/app', 0, 0)",
            "INSERT INTO projects (id, name, created_by, repository_id, created_at, updated_at) \
             VALUES ('p1', 'App', 'u1', 'repo1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) VALUES ('pl1', 'p1', 'main', 0, 0)",
        ])
        .await
    }

    /// The runner Oore starts itself has no labels until its first heartbeat.
    #[tokio::test]
    async fn a_mac_that_says_so_in_its_heartbeat_decides_for_waiting_builds() {
        let daemon = crate::store::test_db::TestDaemon::start(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'owner@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'App', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'main', 0, 0)",
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
               config_snapshot, queued_at, created_at, updated_at) \
             VALUES ('b1', 'p1', 'pl1', 1, 'queued', 'manual', '{\"queued_without_runners\":true}', 0, 0, 0)",
        ])
        .await;
        for (id, os, waits) in [("linux", "linux", true), ("mac", "macos", false)] {
            sqlx::query(
                "INSERT INTO runners (id, name, token_hash, status, capabilities, created_at, updated_at) \
                 VALUES (?1, ?1, ?2, 'offline', '{}', 0, 0)",
            )
            .bind(id)
            .bind(hash_token(id))
            .execute(&daemon.pool)
            .await
            .unwrap();
            let heartbeat = async || {
                let path = format!("/v1/runners/{id}/heartbeat");
                let body = serde_json::json!({
                    "status": "online",
                    "capabilities": { "os": os, "arch": "aarch64" },
                });
                daemon.request("POST", Some(id), &path, Some(body)).await.0
            };
            // A Mac that could not decide at first does so the next time.
            if !waits {
                let refuse = "CREATE TRIGGER refuse BEFORE UPDATE ON builds \
                              BEGIN SELECT RAISE(ABORT, 'no'); END";
                sqlx::query(refuse).execute(&daemon.pool).await.unwrap();
                assert_eq!(heartbeat().await, 500);
                sqlx::query("DROP TRIGGER refuse")
                    .execute(&daemon.pool)
                    .await
                    .unwrap();
            }
            assert_eq!(heartbeat().await, 200);
            let flagged: bool = sqlx::query_scalar(
                "SELECT json_extract(config_snapshot, '$.queued_without_runners') IS NOT NULL FROM builds",
            )
            .fetch_one(&daemon.pool)
            .await
            .unwrap();
            assert_eq!(flagged, waits, "{id}");
        }
    }

    async fn insert_runner(pool: &sqlx::SqlitePool, id: &str, os: &str) {
        let capabilities = serde_json::json!({ "os": os, "arch": "aarch64" });
        let labels = effective_runner_labels(&capabilities, &[]);
        sqlx::query(
            "INSERT INTO runners (id, name, token_hash, status, capabilities, labels, created_at, updated_at) \
             VALUES (?1, ?1, ?1, 'online', ?2, ?3, 0, 0)",
        )
        .bind(id)
        .bind(capabilities.to_string())
        .bind(serde_json::to_string(&labels).unwrap())
        .execute(pool)
        .await
        .unwrap();
    }

    async fn queue_build(pool: &sqlx::SqlitePool, id: &str, number: i64, runs_on: &[&str]) {
        let snapshot = serde_json::json!({ "repository_id": "repo1", "runs_on": runs_on });
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, config_snapshot, queued_at, created_at, updated_at) \
             VALUES (?1, 'p1', 'pl1', ?2, 'queued', 'manual', ?3, ?2, 0, 0)",
        )
        .bind(id)
        .bind(number)
        .bind(snapshot.to_string())
        .execute(pool)
        .await
        .unwrap();
    }

    async fn next_build_id(pool: &sqlx::SqlitePool, runner_id: &str) -> Option<String> {
        next_eligible_build(pool, runner_id, &[])
            .await
            .unwrap()
            .map(|row| row.get("id"))
    }

    #[tokio::test]
    async fn a_join_code_adds_one_runner_for_whoever_made_it() {
        use oore_contract::SetupState;
        let daemon = crate::store::test_db::TestDaemon::start_with_setup(
            &[
                "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
               VALUES ('u1', 'owner@example.com', 'sub', 'owner', 0, 0)",
            ],
            Some(Some(SetupState::Ready)),
        )
        .await;
        let session = daemon.session("u1").await;
        let invite = async || {
            let (status, answer) = daemon
                .request("POST", Some(&session), "/v1/runners/invites", None)
                .await;
            assert_eq!(status, 200, "{answer}");
            answer["code"].as_str().unwrap().to_string()
        };
        let join = async |code: &str| {
            let body = serde_json::json!({
                "code": code, "name": "Builder", "capabilities": { "os": "linux" },
            });
            daemon
                .request("POST", None, "/v1/runners/join", Some(body))
                .await
        };

        let code = invite().await;
        assert!(code.starts_with(RUNNER_JOIN_CODE_PREFIX));
        let (status, joined) = join(&code).await;
        assert_eq!(status, 200, "{joined}");
        assert_eq!(joined["runner"]["registered_by"], "u1");
        assert_eq!(joined["runner"]["labels"], serde_json::json!(["linux"]));
        assert_eq!(join(&code).await.0, 401, "a code works once");

        let late = create_invite(&daemon.pool, "u1", -1).await.unwrap().code;
        assert_eq!(join(&late).await.0, 401);

        let demoted = invite().await;
        sqlx::query("UPDATE users SET role = 'developer' WHERE id = 'u1'")
            .execute(&daemon.pool)
            .await
            .unwrap();
        assert_eq!(
            join(&demoted).await.0,
            401,
            "who made it may no longer add runners"
        );
    }

    #[tokio::test]
    async fn runner_reports_build_identity_for_its_own_build() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        queue_build(&pool, "b1", 1, &[]).await;
        sqlx::query("UPDATE builds SET status = 'running', runner_id = 'mac' WHERE id = 'b1'")
            .execute(&pool)
            .await
            .unwrap();
        let identity = ReportBuildIdentityRequest {
            commit_title: Some("Fix saved addresses\nlonger body".to_string()),
            commit_author: Some(" Mina Patel ".to_string()),
            version_name: Some("2.5.1".to_string()),
            version_code: Some(146),
            release_notes: None,
        };
        assert!(
            !store_build_identity(&pool, "b1", "other", &identity)
                .await
                .unwrap()
        );
        assert!(
            store_build_identity(&pool, "b1", "mac", &identity)
                .await
                .unwrap()
        );
        // A later report without a title keeps the stored one.
        assert!(
            store_build_identity(&pool, "b1", "mac", &ReportBuildIdentityRequest::default())
                .await
                .unwrap()
        );
        let row = sqlx::query("SELECT * FROM builds WHERE id = 'b1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let build = crate::builds::row_to_build(&row);
        assert_eq!(build.commit_title.as_deref(), Some("Fix saved addresses"));
        assert_eq!(build.commit_author.as_deref(), Some("Mina Patel"));
        assert_eq!(build.version_name.as_deref(), Some("2.5.1"));
        assert_eq!(build.version_code, Some(146));
    }

    #[tokio::test]
    async fn linux_build_never_lands_on_a_macos_runner() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        insert_runner(&pool, "linux", "linux").await;
        queue_build(&pool, "linux-build", 1, &["linux"]).await;
        queue_build(&pool, "mac-build", 2, &["macos"]).await;

        // The older Linux build must not block the macOS runner's queue.
        assert_eq!(
            next_build_id(&pool, "mac").await.as_deref(),
            Some("mac-build")
        );
        assert_eq!(
            next_build_id(&pool, "linux").await.as_deref(),
            Some("linux-build")
        );
        assert!(
            !claim_eligible_direct_runner_build(&pool, "linux-build", "mac", "runner:mac", "h")
                .await
                .unwrap()
        );
        assert!(
            claim_eligible_direct_runner_build(&pool, "linux-build", "linux", "runner:linux", "h")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn build_needs_every_runs_on_label() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        queue_build(&pool, "b1", 1, &["macos", "gpu"]).await;
        assert_eq!(next_build_id(&pool, "mac").await, None);

        sqlx::query("UPDATE runners SET labels = ?1 WHERE id = 'mac'")
            .bind(r#"["arm64","gpu","macos"]"#)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(next_build_id(&pool, "mac").await.as_deref(), Some("b1"));
    }

    #[tokio::test]
    async fn builds_from_before_runs_on_match_any_runner() {
        let pool = pool().await;
        insert_runner(&pool, "linux", "linux").await;
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, config_snapshot, queued_at, created_at, updated_at) \
             VALUES ('old', 'p1', 'pl1', 1, 'queued', 'manual', '{\"repository_id\":\"repo1\"}', 1, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(next_build_id(&pool, "linux").await.as_deref(), Some("old"));
    }

    async fn limit_pipeline(pool: &sqlx::SqlitePool, pipeline_id: &str, max_concurrent: u32) {
        sqlx::query("UPDATE pipelines SET concurrency = ?1 WHERE id = ?2")
            .bind(
                serde_json::json!({ "cancel_previous": false, "max_concurrent": max_concurrent })
                    .to_string(),
            )
            .bind(pipeline_id)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn claim(pool: &sqlx::SqlitePool, runner_id: &str) -> Option<String> {
        let build_id = next_build_id(pool, runner_id).await?;
        let actor = format!("runner:{runner_id}");
        claim_eligible_direct_runner_build(pool, &build_id, runner_id, &actor, "h")
            .await
            .unwrap()
            .then_some(build_id)
    }

    #[tokio::test]
    async fn max_concurrent_holds_extra_builds_in_the_queue_in_order() {
        let pool = pool().await;
        insert_runner(&pool, "mac1", "macos").await;
        insert_runner(&pool, "mac2", "macos").await;
        limit_pipeline(&pool, "pl1", 1).await;
        queue_build(&pool, "b1", 1, &[]).await;
        queue_build(&pool, "b2", 2, &[]).await;
        queue_build(&pool, "b3", 3, &[]).await;

        assert_eq!(claim(&pool, "mac1").await.as_deref(), Some("b1"));
        // A free runner leaves the next build queued while the slot is taken.
        assert_eq!(claim(&pool, "mac2").await, None);
        assert_eq!(
            build_status(&pool, "b2").await,
            ("queued".to_string(), None)
        );
        // A claim that raced the first one is refused when it writes.
        assert!(
            !claim_eligible_direct_runner_build(&pool, "b2", "mac2", "runner:mac2", "h")
                .await
                .unwrap()
        );

        // Running still holds the slot; finishing frees it for the oldest build.
        set_build(&pool, "b1", "running", Some("mac1")).await;
        assert_eq!(claim(&pool, "mac2").await, None);
        set_build(&pool, "b1", "succeeded", Some("mac1")).await;
        assert_eq!(claim(&pool, "mac2").await.as_deref(), Some("b2"));
        assert_eq!(claim(&pool, "mac1").await, None);
    }

    #[tokio::test]
    async fn max_concurrent_two_takes_exactly_two_builds() {
        let pool = pool().await;
        for runner in ["mac1", "mac2", "mac3"] {
            insert_runner(&pool, runner, "macos").await;
        }
        limit_pipeline(&pool, "pl1", 2).await;
        queue_build(&pool, "b1", 1, &[]).await;
        queue_build(&pool, "b2", 2, &[]).await;
        queue_build(&pool, "b3", 3, &[]).await;

        assert_eq!(claim(&pool, "mac1").await.as_deref(), Some("b1"));
        assert_eq!(claim(&pool, "mac2").await.as_deref(), Some("b2"));
        assert_eq!(claim(&pool, "mac3").await, None);
        assert!(
            !claim_eligible_direct_runner_build(&pool, "b3", "mac3", "runner:mac3", "h")
                .await
                .unwrap()
        );
        assert_eq!(
            build_status(&pool, "b3").await,
            ("queued".to_string(), None)
        );
    }

    #[tokio::test]
    async fn the_slot_count_reads_the_active_builds_index() {
        let pool = pool().await;
        let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {NEXT_ELIGIBLE_BUILD_SQL}"
        )))
        .bind("mac")
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|row| row.get("detail"))
        .collect();
        assert!(
            plan.iter()
                .any(|detail| detail.contains("idx_builds_pipeline_active")),
            "{plan:#?}"
        );
    }

    #[tokio::test]
    async fn max_concurrent_counts_only_its_own_pipeline() {
        let pool = pool().await;
        sqlx::query(
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl2', 'p1', 'nightly', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for runner in ["mac1", "mac2", "mac3"] {
            insert_runner(&pool, runner, "macos").await;
        }
        limit_pipeline(&pool, "pl1", 1).await;
        queue_build(&pool, "b1", 1, &[]).await;
        queue_build(&pool, "b2", 2, &[]).await;
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, config_snapshot, queued_at, created_at, updated_at) \
             VALUES ('other', 'p1', 'pl2', 3, 'queued', 'manual', '{\"repository_id\":\"repo1\"}', 3, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(claim(&pool, "mac1").await.as_deref(), Some("b1"));
        // The full pipeline's older build does not block the other pipeline.
        assert_eq!(claim(&pool, "mac2").await.as_deref(), Some("other"));
        assert_eq!(claim(&pool, "mac3").await, None);
    }

    #[tokio::test]
    async fn a_pipeline_without_max_concurrent_is_unlimited() {
        let pool = pool().await;
        insert_runner(&pool, "mac1", "macos").await;
        insert_runner(&pool, "mac2", "macos").await;
        sqlx::query("UPDATE pipelines SET concurrency = '{\"cancel_previous\":true,\"max_concurrent\":null}'")
            .execute(&pool)
            .await
            .unwrap();
        queue_build(&pool, "b1", 1, &[]).await;
        queue_build(&pool, "b2", 2, &[]).await;

        assert_eq!(claim(&pool, "mac1").await.as_deref(), Some("b1"));
        assert_eq!(claim(&pool, "mac2").await.as_deref(), Some("b2"));
    }

    fn metrics(disk_free_bytes: u64) -> RunnerMetrics {
        RunnerMetrics {
            cpu_percent: 10.0,
            memory_used_bytes: GIB,
            memory_total_bytes: 16 * GIB,
            disk_free_bytes,
            disk_total_bytes: 500 * GIB,
            cache_bytes: None,
            collected_at: None,
        }
    }

    async fn disk_incident(pool: &sqlx::SqlitePool) -> Option<(String, String)> {
        sqlx::query(
            "SELECT status, severity FROM operator_incidents WHERE deduplication_key = 'runner-disk:mac'",
        )
        .fetch_optional(pool)
        .await
        .unwrap()
        .map(|row| (row.get("status"), row.get("severity")))
    }

    #[tokio::test]
    async fn low_disk_opens_escalates_and_resolves_an_incident() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;

        let low = metrics(15 * GIB);
        record_disk_pressure(
            &pool,
            "mac",
            "mac",
            &low,
            runner_disk_pressure(low.disk_free_bytes),
        )
        .await
        .unwrap();
        assert_eq!(
            disk_incident(&pool).await,
            Some(("open".into(), "warning".into()))
        );
        let notified: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM operator_incident_notifications")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(notified, 1);

        let critical = metrics(5 * GIB);
        record_disk_pressure(
            &pool,
            "mac",
            "mac",
            &critical,
            runner_disk_pressure(critical.disk_free_bytes),
        )
        .await
        .unwrap();
        assert_eq!(
            disk_incident(&pool).await,
            Some(("open".into(), "critical".into()))
        );

        record_disk_pressure(&pool, "mac", "mac", &metrics(100 * GIB), None)
            .await
            .unwrap();
        assert_eq!(
            disk_incident(&pool).await,
            Some(("resolved".into(), "critical".into()))
        );
    }

    #[tokio::test]
    async fn purge_request_clears_only_once_the_runner_caught_up() {
        let pool = crate::store::test_db::pool_with_sql(&[
            "INSERT INTO runners (id, name, token_hash, status, capabilities, created_at, updated_at, cache_purge_requested_at) \
             VALUES ('r1', 'Mac Studio', 'hash', 'online', '{}', 0, 0, 100)",
        ])
        .await;

        assert_eq!(
            settle_cache_purge_request(&pool, "r1", None).await.unwrap(),
            Some(100)
        );
        assert_eq!(
            settle_cache_purge_request(&pool, "r1", Some(99))
                .await
                .unwrap(),
            Some(100)
        );
        assert_eq!(
            settle_cache_purge_request(&pool, "r1", Some(100))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            settle_cache_purge_request(&pool, "r1", Some(100))
                .await
                .unwrap(),
            None
        );
    }

    async fn build_status(pool: &sqlx::SqlitePool, id: &str) -> (String, Option<String>) {
        let row = sqlx::query("SELECT status, runner_id FROM builds WHERE id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        (row.get("status"), row.get("runner_id"))
    }

    async fn last_event(pool: &sqlx::SqlitePool, id: &str) -> (String, String, Option<String>) {
        let row = sqlx::query(
            "SELECT from_status, to_status, reason FROM build_events \
             WHERE build_id = ?1 ORDER BY rowid DESC LIMIT 1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
        (
            row.get("from_status"),
            row.get("to_status"),
            row.get("reason"),
        )
    }

    async fn set_build(pool: &sqlx::SqlitePool, id: &str, status: &str, runner: Option<&str>) {
        sqlx::query("UPDATE builds SET status = ?1, runner_id = ?2, updated_at = 0 WHERE id = ?3")
            .bind(status)
            .bind(runner)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_claim_assigns_the_build_in_one_step() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        queue_build(&pool, "b1", 1, &[]).await;

        assert!(
            claim_eligible_direct_runner_build(&pool, "b1", "mac", "runner:mac", "hash")
                .await
                .unwrap()
        );
        assert_eq!(
            build_status(&pool, "b1").await,
            ("assigned".to_string(), Some("mac".to_string()))
        );
        let hash: Option<String> =
            sqlx::query_scalar("SELECT signing_token_hash FROM builds WHERE id = 'b1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(hash.as_deref(), Some("hash"));
        let transitions: Vec<(String, String)> = sqlx::query_as(
            "SELECT from_status, to_status FROM build_events WHERE build_id = 'b1' ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            transitions,
            [
                ("queued".to_string(), "scheduled".to_string()),
                ("scheduled".to_string(), "assigned".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_assignment_leaves_the_build_queued() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        queue_build(&pool, "b1", 1, &[]).await;
        sqlx::query(
            "CREATE TRIGGER fail_assign BEFORE UPDATE OF status ON builds \
             WHEN NEW.status = 'assigned' BEGIN SELECT RAISE(ABORT, 'busy'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert!(
            claim_eligible_direct_runner_build(&pool, "b1", "mac", "runner:mac", "hash")
                .await
                .is_err()
        );
        assert_eq!(
            build_status(&pool, "b1").await,
            ("queued".to_string(), None)
        );
        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM build_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(events, 0);

        sqlx::query("DROP TRIGGER fail_assign")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            claim_eligible_direct_runner_build(&pool, "b1", "mac", "runner:mac", "hash")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_scheduled_build_left_by_an_interrupted_claim_is_requeued() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        queue_build(&pool, "b1", 1, &[]).await;
        set_build(&pool, "b1", "scheduled", None).await;

        assert!(
            crate::background::requeue_expired_claims(&pool, 59)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::background::requeue_expired_claims(&pool, 61)
                .await
                .unwrap(),
            ["b1"]
        );
        assert_eq!(build_status(&pool, "b1").await.0, "queued");
        assert_eq!(
            last_event(&pool, "b1").await,
            (
                "scheduled".to_string(),
                "queued".to_string(),
                Some("runner claim was interrupted".to_string())
            )
        );
        assert_eq!(next_build_id(&pool, "mac").await.as_deref(), Some("b1"));
    }

    #[tokio::test]
    async fn a_restarted_runner_releases_the_builds_it_held() {
        let pool = pool().await;
        let scheduler = crate::scheduler::Scheduler::new(16);
        let mut events = scheduler.subscribe_events();
        insert_runner(&pool, "mac", "macos").await;
        insert_runner(&pool, "other", "macos").await;
        queue_build(&pool, "running", 1, &[]).await;
        queue_build(&pool, "assigned", 2, &[]).await;
        queue_build(&pool, "elsewhere", 3, &[]).await;
        set_build(&pool, "running", "running", Some("mac")).await;
        set_build(&pool, "assigned", "assigned", Some("mac")).await;
        set_build(&pool, "elsewhere", "running", Some("other")).await;

        let failed = release_runner_builds(&pool, &scheduler, "mac", "runner restarted")
            .await
            .unwrap();
        assert_eq!(failed, ["running"]);
        assert_eq!(
            build_status(&pool, "running").await,
            ("failed".to_string(), None)
        );
        assert_eq!(
            last_event(&pool, "running").await,
            (
                "running".to_string(),
                "failed".to_string(),
                Some("runner restarted".to_string())
            )
        );
        assert_eq!(
            build_status(&pool, "assigned").await,
            ("queued".to_string(), None)
        );
        assert_eq!(build_status(&pool, "elsewhere").await.0, "running");

        let event = events.try_recv().unwrap();
        assert_eq!(event.build_id, "running");
        assert_eq!(event.to_status, "failed");
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_claim_keeps_the_builds_the_runner_still_runs() {
        let pool = pool().await;
        let scheduler = crate::scheduler::Scheduler::new(16);
        insert_runner(&pool, "mac", "macos").await;
        queue_build(&pool, "kept", 1, &[]).await;
        queue_build(&pool, "lost", 2, &[]).await;
        set_build(&pool, "kept", "running", Some("mac")).await;
        set_build(&pool, "lost", "running", Some("mac")).await;

        let failed = release_runner_builds_except(
            &pool,
            &scheduler,
            "mac",
            &["kept".to_string()],
            "runner lost it",
        )
        .await
        .unwrap();
        assert_eq!(failed, ["lost"]);
        assert_eq!(build_status(&pool, "kept").await.0, "running");
        assert_eq!(build_status(&pool, "lost").await.0, "failed");
    }

    #[tokio::test]
    async fn a_runner_takes_builds_up_to_its_concurrent_build_limit() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        for (id, number) in [("b1", 1), ("b2", 2), ("b3", 3)] {
            queue_build(&pool, id, number, &[]).await;
        }

        // The default limit is one build.
        assert_eq!(claim(&pool, "mac").await.as_deref(), Some("b1"));
        assert_eq!(next_build_id(&pool, "mac").await, None);
        assert!(
            !claim_eligible_direct_runner_build(&pool, "b2", "mac", "runner:mac", "h")
                .await
                .unwrap()
        );

        sqlx::query("UPDATE runners SET max_concurrent_builds = 2 WHERE id = 'mac'")
            .execute(&pool)
            .await
            .unwrap();
        set_build(&pool, "b1", "running", Some("mac")).await;
        assert_eq!(claim(&pool, "mac").await.as_deref(), Some("b2"));
        assert_eq!(next_build_id(&pool, "mac").await, None);

        // A finished build frees its slot.
        set_build(&pool, "b1", "succeeded", Some("mac")).await;
        assert_eq!(claim(&pool, "mac").await.as_deref(), Some("b3"));
    }

    #[tokio::test]
    async fn a_build_fails_once_its_runner_stops_heart_beating() {
        let pool = pool().await;
        let scheduler = crate::scheduler::Scheduler::new(16);
        insert_runner(&pool, "gone", "macos").await;
        insert_runner(&pool, "alive", "macos").await;
        queue_build(&pool, "b1", 1, &[]).await;
        queue_build(&pool, "b2", 2, &[]).await;
        set_build(&pool, "b1", "running", Some("gone")).await;
        set_build(&pool, "b2", "running", Some("alive")).await;
        sqlx::query("UPDATE runners SET last_heartbeat_at = 1000 WHERE id = 'gone'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE runners SET last_heartbeat_at = 1290 WHERE id = 'alive'")
            .execute(&pool)
            .await
            .unwrap();

        assert!(
            crate::background::fail_builds_of_lost_runners(&pool, &scheduler, 1299)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::background::fail_builds_of_lost_runners(&pool, &scheduler, 1301)
                .await
                .unwrap(),
            ["b1"]
        );
        assert_eq!(build_status(&pool, "b1").await.0, "failed");
        assert_eq!(
            last_event(&pool, "b1").await.2.as_deref(),
            Some("Lost contact with the runner: it stopped sending heartbeats")
        );
        assert_eq!(build_status(&pool, "b2").await.0, "running");
    }

    #[tokio::test]
    async fn the_files_size_budgets_are_kept_in_the_snapshot_with_the_result() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        let budgets = r#"[{"platform":"android","source":"targets.android.budgets","budget":{"mode":"fail","rules":[{"kind":"aab","max_bytes":10}]}}]"#;
        let snapshot = |pool: sqlx::SqlitePool, id: &'static str| async move {
            let raw: String =
                sqlx::query_scalar("SELECT config_snapshot FROM builds WHERE id = ?1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            serde_json::from_str::<serde_json::Value>(&raw).unwrap()
        };
        for (id, number, sent) in [
            ("b1", 1, Some(budgets)),
            ("b2", 2, Some("[]")),
            ("b3", 3, None),
        ] {
            queue_build(&pool, id, number, &[]).await;
            set_build(&pool, id, "running", Some("mac")).await;
            // As a rerun would have copied it.
            sqlx::query(
                "UPDATE builds SET config_snapshot = json_set(config_snapshot, '$.file_size_budgets', json('[1]')) WHERE id = ?1 AND ?2",
            )
            .bind(id)
            .bind(id != "b1")
            .execute(&pool)
            .await
            .unwrap();
            transition_build_with_results(
                &pool,
                id,
                None,
                BuildStatus::Succeeded,
                Some("runner:mac"),
                None,
                Some(RunnerResults {
                    step_results: Some("[]"),
                    exit_code: Some(0),
                    file_size_budgets: sent,
                }),
            )
            .await
            .unwrap();
        }

        let b1 = snapshot(pool.clone(), "b1").await;
        assert_eq!(b1["file_size_budgets"][0]["budget"]["mode"], "fail");
        assert_eq!(b1["repository_id"], "repo1");
        // The file sets none now.
        assert!(
            snapshot(pool.clone(), "b2")
                .await
                .get("file_size_budgets")
                .is_none()
        );
        // A runner that sends nothing leaves the snapshot alone.
        assert_eq!(
            snapshot(pool.clone(), "b3").await["file_size_budgets"],
            serde_json::json!([1])
        );
    }

    #[test]
    fn runner_sent_budgets_are_checked_before_they_are_kept() {
        let sent: Vec<oore_contract::TargetSizeBudget> = serde_json::from_value(serde_json::json!([
            {"platform":"android","source":"targets.android.budgets\nforged line","budget":{"mode":"fail","rules":[{"kind":"aab","max_bytes":10}]}},
            {"platform":"android","source":"second","budget":{"mode":"fail","rules":[{"kind":"apk","max_bytes":10}]}},
            {"platform":"ios","source":"x".repeat(500),"budget":{"mode":"fail","rules":[{"kind":"ipa","max_bytes":0}]}},
        ]))
        .unwrap();
        let kept = super::checked_file_size_budgets("b1", &sent);
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].source, "targets.android.budgets forged line");
        assert_eq!(kept[0].budget.rules[0].max_bytes, Some(10));

        let long: Vec<oore_contract::TargetSizeBudget> =
            serde_json::from_value(serde_json::json!([
                {"platform":"ios","source":"y".repeat(500),"budget":{"mode":"warn","rules":[]}},
            ]))
            .unwrap();
        assert_eq!(
            super::checked_file_size_budgets("b1", &long)[0]
                .source
                .len(),
            128
        );

        let blank: Vec<oore_contract::TargetSizeBudget> =
            serde_json::from_value(serde_json::json!([
                {"platform":"ios","source":" \n\t ","budget":{"mode":"warn","rules":[]}},
            ]))
            .unwrap();
        assert_eq!(
            super::checked_file_size_budgets("b1", &blank)[0].source,
            ".oore.yaml"
        );
    }

    async fn claim_of(pool: &sqlx::SqlitePool, id: &str) -> BuildClaim {
        let row = sqlx::query("SELECT runner_id, signing_token_hash FROM builds WHERE id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        BuildClaim::from_row(&row)
    }

    async fn claim_b1(pool: &sqlx::SqlitePool, runner_id: &str, grant: &str) -> BuildClaim {
        let actor = format!("runner:{runner_id}");
        assert!(
            claim_eligible_direct_runner_build(pool, "b1", runner_id, &actor, grant)
                .await
                .unwrap()
        );
        claim_of(pool, "b1").await
    }

    async fn report(
        pool: &sqlx::SqlitePool,
        claim: &BuildClaim,
        status: BuildStatus,
    ) -> Result<oore_contract::Build, ApiFailure> {
        transition_build_with_results(pool, "b1", Some(claim), status, None, None, None).await
    }

    /// A runner repeats the report when it never got the answer to the first.
    #[tokio::test]
    async fn repeating_the_running_report_succeeds_without_a_second_event() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        queue_build(&pool, "b1", 1, &[]).await;
        let claim = claim_b1(&pool, "mac", "grant").await;

        let first = report(&pool, &claim, BuildStatus::Running).await.unwrap();
        let again = report(&pool, &claim, BuildStatus::Running).await.unwrap();

        assert_eq!(again.status, "running");
        assert_eq!(again.started_at, first.started_at);
        let started: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM build_events WHERE build_id = 'b1' AND to_status = 'running'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(started, 1);
        report(&pool, &claim, BuildStatus::Succeeded).await.unwrap();
    }

    #[tokio::test]
    async fn a_late_change_cannot_touch_a_build_claimed_again() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        insert_runner(&pool, "mini", "macos").await;
        queue_build(&pool, "b1", 1, &[]).await;
        let old = claim_b1(&pool, "mac", "grant-1").await;

        for (runner_id, grant) in [("mini", "grant-2"), ("mac", "grant-3")] {
            transition_build(&pool, "b1", BuildStatus::Queued, None, None)
                .await
                .unwrap();
            let new = claim_b1(&pool, runner_id, grant).await;
            // The old runner's report, and the lease monitor's requeue.
            for late in [BuildStatus::Running, BuildStatus::Queued] {
                let (status, _) = report(&pool, &old, late).await.unwrap_err();
                assert_eq!(status, StatusCode::CONFLICT);
            }
            assert_eq!(claim_of(&pool, "b1").await, new);
            assert_eq!(build_status(&pool, "b1").await.0, "assigned");
        }
    }

    #[tokio::test]
    async fn a_status_change_rolls_back_when_its_event_cannot_be_recorded() {
        let pool = pool().await;
        insert_runner(&pool, "mac", "macos").await;
        queue_build(&pool, "b1", 1, &[]).await;
        set_build(&pool, "b1", "running", Some("mac")).await;
        sqlx::query(
            "CREATE TRIGGER fail_events BEFORE INSERT ON build_events \
             BEGIN SELECT RAISE(ABORT, 'busy'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let results = RunnerResults {
            step_results: Some("[]"),
            exit_code: Some(0),
            file_size_budgets: None,
        };
        let (status, _) = transition_build_with_results(
            &pool,
            "b1",
            None,
            BuildStatus::Succeeded,
            Some("runner:mac"),
            None,
            Some(results),
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            build_status(&pool, "b1").await,
            ("running".to_string(), Some("mac".to_string()))
        );
        let exit_code: Option<i64> =
            sqlx::query_scalar("SELECT exit_code FROM builds WHERE id = 'b1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(exit_code, None);

        // Once the event can be written, the status and results land together.
        sqlx::query("DROP TRIGGER fail_events")
            .execute(&pool)
            .await
            .unwrap();
        let results = RunnerResults {
            step_results: Some("[]"),
            exit_code: Some(0),
            file_size_budgets: None,
        };
        let build = transition_build_with_results(
            &pool,
            "b1",
            None,
            BuildStatus::Succeeded,
            Some("runner:mac"),
            None,
            Some(results),
        )
        .await
        .unwrap();
        assert_eq!(build.status, "succeeded");
        assert_eq!(build.exit_code, Some(0));
    }
}
