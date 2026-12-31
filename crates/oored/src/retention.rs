//! Build retention policy settings and cleanup endpoints.

use std::str::FromStr;

use axum::Json;
use axum::extract::{Path, State};
use oore_contract::{
    EffectiveProjectRetentionResponse, ProjectRetentionOverride, RetentionCleanupSummary,
    RetentionCleanupSummaryResponse, RetentionCleanupTarget, RetentionPolicy,
    RetentionPolicyResponse, UpdateProjectRetentionOverrideRequest, UpdateRetentionPolicyRequest,
};
use sqlx::Row;

use crate::AppState;
use crate::background::TERMINAL_BUILD_STATUSES;
use crate::extractors::AuthUser;
use crate::project_rbac::ProjectPermission;
use crate::rbac::check_permission;
use crate::util::{ApiFailure, ApiResult, bad_request, log_internal_err, now_unix};

const RETENTION_PERMISSION_RESOURCE: &str = "instance_settings";

/// 100 years. No build is that old, so a larger number is a mistake.
const MAX_RETENTION_DAYS: i64 = 36_500;

fn default_policy() -> RetentionPolicy {
    RetentionPolicy {
        enabled: false,
        max_age_days: None,
        max_builds_per_project: None,
        max_artifact_size_bytes: None,
        cleanup_target: RetentionCleanupTarget::ArtifactsOnly,
        keep_statuses: Vec::new(),
        dry_run: false,
        cleanup_interval_secs: 3600,
        artifact_ttl_days: None,
        updated_at: None,
    }
}

fn validate_retention_limits(
    max_age_days: Option<i64>,
    max_builds_per_project: Option<i64>,
    max_artifact_size_bytes: Option<i64>,
    artifact_ttl_days: Option<i64>,
    keep_statuses: &[String],
) -> Result<(), ApiFailure> {
    for (field, value) in [
        ("max_age_days", max_age_days),
        ("max_builds_per_project", max_builds_per_project),
        ("max_artifact_size_bytes", max_artifact_size_bytes),
        ("artifact_ttl_days", artifact_ttl_days),
    ] {
        if value.is_some_and(|value| value < 1) {
            return Err(bad_request(
                "validation_error",
                format!("{field} must be at least 1"),
            ));
        }
    }
    for (field, value) in [
        ("max_age_days", max_age_days),
        ("artifact_ttl_days", artifact_ttl_days),
    ] {
        if value.is_some_and(|value| value > MAX_RETENTION_DAYS) {
            return Err(bad_request(
                "validation_error",
                format!("{field} must be at most {MAX_RETENTION_DAYS}"),
            ));
        }
    }
    if !keep_statuses.iter().all(|status| is_kept_status(status)) {
        return Err(bad_request(
            "validation_error",
            format!(
                "keep_statuses may only contain: {}, {EXPIRED}",
                TERMINAL_BUILD_STATUSES.join(", ")
            ),
        ));
    }

    Ok(())
}

/// Keeps builds that expired before Oore recorded what they had ended with.
const EXPIRED: &str = "expired";

fn is_kept_status(status: &str) -> bool {
    TERMINAL_BUILD_STATUSES.contains(&status) || status == EXPIRED
}

/// A stored policy as a client may send it back. Any word and any number
/// could be stored before: a word that keeps nothing is left out, and a day
/// count past the limit, which no build reaches either way, reads as the
/// limit.
fn sendable(days: &mut Option<i64>, keep_statuses: Option<&mut Vec<String>>) {
    if let Some(days) = days {
        *days = (*days).min(MAX_RETENTION_DAYS);
    }
    if let Some(keep) = keep_statuses {
        keep.retain(|status| is_kept_status(status));
    }
}

async fn project_pool_with_permission(
    state: &AppState,
    auth: &AuthUser,
    project_id: &str,
    permission: ProjectPermission,
) -> Result<sqlx::SqlitePool, ApiFailure> {
    let pool = state.db.clone();

    crate::project_rbac::require_project_access(&pool, &auth.0, project_id, permission).await?;

    crate::project_rbac::require_project_exists(&pool, project_id).await?;

    Ok(pool)
}

pub async fn load_global_policy(pool: &sqlx::SqlitePool) -> Result<RetentionPolicy, sqlx::Error> {
    let row = sqlx::query("SELECT * FROM retention_policy WHERE id = 1")
        .fetch_optional(pool)
        .await?;

    let Some(row) = row else {
        return Ok(default_policy());
    };

    Ok(RetentionPolicy {
        enabled: row.get::<i32, _>("enabled") != 0,
        max_age_days: row.get("max_age_days"),
        max_builds_per_project: row.get("max_builds_per_project"),
        max_artifact_size_bytes: row.get("max_artifact_size_bytes"),
        cleanup_target: RetentionCleanupTarget::from_str(row.get::<&str, _>("cleanup_target"))
            .unwrap_or(RetentionCleanupTarget::ArtifactsOnly),
        keep_statuses: serde_json::from_str(row.get::<&str, _>("keep_statuses"))
            .unwrap_or_default(),
        dry_run: row.get::<i32, _>("dry_run") != 0,
        cleanup_interval_secs: row.get("cleanup_interval_secs"),
        artifact_ttl_days: row.get("artifact_ttl_days"),
        updated_at: Some(row.get::<i64, _>("updated_at")),
    })
}

async fn load_project_override(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> Result<Option<ProjectRetentionOverride>, sqlx::Error> {
    let row = sqlx::query("SELECT * FROM project_retention_overrides WHERE project_id = ?1")
        .bind(project_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|row| ProjectRetentionOverride {
        project_id: project_id.to_string(),
        enabled: row.get::<Option<i32>, _>("enabled").map(|v| v != 0),
        max_age_days: row.get("max_age_days"),
        max_builds_per_project: row.get("max_builds_per_project"),
        max_artifact_size_bytes: row.get("max_artifact_size_bytes"),
        cleanup_target: row
            .get::<Option<String>, _>("cleanup_target")
            .and_then(|s| RetentionCleanupTarget::from_str(&s).ok()),
        keep_statuses: row
            .get::<Option<String>, _>("keep_statuses")
            .and_then(|s| serde_json::from_str(&s).ok()),
        artifact_ttl_days: row.get("artifact_ttl_days"),
        updated_at: Some(row.get::<i64, _>("updated_at")),
    }))
}

/// Load the effective retention policy for a project (global merged with project override).
///
/// Used by artifact creation to compute per-artifact expiry and by the background
/// cleanup task.  Falls back to the global policy when no project override exists.
pub async fn load_effective_policy(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> Result<RetentionPolicy, sqlx::Error> {
    let global = load_global_policy(pool).await?;

    Ok(match load_project_override(pool, project_id).await? {
        Some(ovr) => merge_override(&global, &ovr),
        None => global,
    })
}

fn merge_override(global: &RetentionPolicy, ovr: &ProjectRetentionOverride) -> RetentionPolicy {
    RetentionPolicy {
        enabled: ovr.enabled.unwrap_or(global.enabled),
        max_age_days: ovr.max_age_days.or(global.max_age_days),
        max_builds_per_project: ovr.max_builds_per_project.or(global.max_builds_per_project),
        max_artifact_size_bytes: ovr
            .max_artifact_size_bytes
            .or(global.max_artifact_size_bytes),
        cleanup_target: ovr.cleanup_target.unwrap_or(global.cleanup_target),
        keep_statuses: ovr
            .keep_statuses
            .clone()
            .unwrap_or_else(|| global.keep_statuses.clone()),
        dry_run: global.dry_run,
        cleanup_interval_secs: global.cleanup_interval_secs,
        artifact_ttl_days: ovr.artifact_ttl_days.or(global.artifact_ttl_days),
        updated_at: ovr.updated_at.or(global.updated_at),
    }
}

pub async fn get_retention_policy(
    State(state): State<std::sync::Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<RetentionPolicyResponse> {
    check_permission(
        &state.enforcer,
        &auth.0.role,
        RETENTION_PERMISSION_RESOURCE,
        "read",
    )
    .await?;

    let pool = &state.db;

    let mut policy = load_global_policy(pool).await.map_err(log_internal_err(
        "internal_error",
        "Failed to load retention policy",
    ))?;
    sendable(&mut policy.max_age_days, Some(&mut policy.keep_statuses));
    sendable(&mut policy.artifact_ttl_days, None);

    Ok(Json(RetentionPolicyResponse { policy }))
}

pub async fn update_retention_policy(
    State(state): State<std::sync::Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<UpdateRetentionPolicyRequest>,
) -> ApiResult<RetentionPolicyResponse> {
    check_permission(
        &state.enforcer,
        &auth.0.role,
        RETENTION_PERMISSION_RESOURCE,
        "write",
    )
    .await?;

    // Validate numeric fields to prevent self-DoS (tight loop) or mass deletion (negative values)
    if req.cleanup_interval_secs < 60 {
        return Err(bad_request(
            "validation_error",
            "cleanup_interval_secs must be at least 60",
        ));
    }
    validate_retention_limits(
        req.max_age_days,
        req.max_builds_per_project,
        req.max_artifact_size_bytes,
        req.artifact_ttl_days,
        &req.keep_statuses,
    )?;

    let now = now_unix();
    let keep_statuses_json =
        serde_json::to_string(&req.keep_statuses).unwrap_or_else(|_| "[]".to_string());

    let pool = &state.db;

    sqlx::query(
        "INSERT INTO retention_policy (id, enabled, max_age_days, max_builds_per_project, \
         max_artifact_size_bytes, cleanup_target, keep_statuses, dry_run, cleanup_interval_secs, \
         artifact_ttl_days, updated_by, created_at, updated_at) \
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11) \
         ON CONFLICT(id) DO UPDATE SET \
         enabled = ?1, max_age_days = ?2, max_builds_per_project = ?3, \
         max_artifact_size_bytes = ?4, cleanup_target = ?5, keep_statuses = ?6, \
         dry_run = ?7, cleanup_interval_secs = ?8, artifact_ttl_days = ?9, \
         updated_by = ?10, updated_at = ?11",
    )
    .bind(req.enabled as i32)
    .bind(req.max_age_days)
    .bind(req.max_builds_per_project)
    .bind(req.max_artifact_size_bytes)
    .bind(req.cleanup_target.to_string())
    .bind(&keep_statuses_json)
    .bind(req.dry_run as i32)
    .bind(req.cleanup_interval_secs)
    .bind(req.artifact_ttl_days)
    .bind(&auth.0.user_id)
    .bind(now)
    .execute(pool)
    .await
    .map_err(log_internal_err(
        "internal_error",
        "Failed to update retention policy",
    ))?;

    let details = serde_json::to_string(&serde_json::json!({
        "enabled": req.enabled,
        "max_age_days": req.max_age_days,
        "max_builds_per_project": req.max_builds_per_project,
        "max_artifact_size_bytes": req.max_artifact_size_bytes,
        "cleanup_target": req.cleanup_target.to_string(),
        "dry_run": req.dry_run,
    }))
    .ok();

    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "update_retention_policy",
        "retention_policy",
        Some("global"),
        details.as_deref(),
    )
    .await;

    let policy = load_global_policy(pool).await.map_err(log_internal_err(
        "internal_error",
        "Failed to reload retention policy",
    ))?;

    Ok(Json(RetentionPolicyResponse { policy }))
}

pub async fn get_project_retention(
    State(state): State<std::sync::Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<EffectiveProjectRetentionResponse> {
    let pool =
        project_pool_with_permission(&state, &auth, &project_id, ProjectPermission::Read).await?;

    let mut global = load_global_policy(&pool).await.map_err(log_internal_err(
        "internal_error",
        "Failed to load retention policy",
    ))?;
    sendable(&mut global.max_age_days, Some(&mut global.keep_statuses));
    sendable(&mut global.artifact_ttl_days, None);

    let mut project_override =
        load_project_override(&pool, &project_id)
            .await
            .map_err(log_internal_err(
                "internal_error",
                "Failed to load project retention override",
            ))?;

    if let Some(ovr) = project_override.as_mut() {
        sendable(&mut ovr.max_age_days, ovr.keep_statuses.as_mut());
        sendable(&mut ovr.artifact_ttl_days, None);
    }

    if let Some(ovr) = project_override {
        let effective = merge_override(&global, &ovr);
        Ok(Json(EffectiveProjectRetentionResponse {
            effective,
            has_override: true,
            override_fields: Some(ovr),
        }))
    } else {
        Ok(Json(EffectiveProjectRetentionResponse {
            effective: global,
            has_override: false,
            override_fields: None,
        }))
    }
}

pub async fn update_project_retention(
    State(state): State<std::sync::Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Json(req): Json<UpdateProjectRetentionOverrideRequest>,
) -> ApiResult<EffectiveProjectRetentionResponse> {
    let pool =
        project_pool_with_permission(&state, &auth, &project_id, ProjectPermission::Write).await?;
    validate_retention_limits(
        req.max_age_days,
        req.max_builds_per_project,
        req.max_artifact_size_bytes,
        req.artifact_ttl_days,
        req.keep_statuses.as_deref().unwrap_or_default(),
    )?;

    let now = now_unix();
    let keep_statuses_json = req
        .keep_statuses
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());
    let cleanup_target_str = req.cleanup_target.map(|t| t.to_string());

    sqlx::query(
        "INSERT INTO project_retention_overrides \
         (project_id, enabled, max_age_days, max_builds_per_project, max_artifact_size_bytes, \
          cleanup_target, keep_statuses, artifact_ttl_days, updated_by, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10) \
         ON CONFLICT(project_id) DO UPDATE SET \
         enabled = ?2, max_age_days = ?3, max_builds_per_project = ?4, \
         max_artifact_size_bytes = ?5, cleanup_target = ?6, keep_statuses = ?7, \
         artifact_ttl_days = ?8, updated_by = ?9, updated_at = ?10",
    )
    .bind(&project_id)
    .bind(req.enabled.map(|v| v as i32))
    .bind(req.max_age_days)
    .bind(req.max_builds_per_project)
    .bind(req.max_artifact_size_bytes)
    .bind(&cleanup_target_str)
    .bind(&keep_statuses_json)
    .bind(req.artifact_ttl_days)
    .bind(&auth.0.user_id)
    .bind(now)
    .execute(&pool)
    .await
    .map_err(log_internal_err(
        "internal_error",
        "Failed to update project retention override",
    ))?;

    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "update_project_retention",
        "project_retention",
        Some(&project_id),
        None,
    )
    .await;

    // Re-fetch to return the effective policy
    get_project_retention(State(state), auth, Path(project_id)).await
}

pub async fn delete_project_retention(
    State(state): State<std::sync::Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<EffectiveProjectRetentionResponse> {
    let pool =
        project_pool_with_permission(&state, &auth, &project_id, ProjectPermission::Write).await?;

    sqlx::query("DELETE FROM project_retention_overrides WHERE project_id = ?1")
        .bind(&project_id)
        .execute(&pool)
        .await
        .map_err(log_internal_err(
            "internal_error",
            "Failed to delete project retention override",
        ))?;

    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "delete_project_retention",
        "project_retention",
        Some(&project_id),
        None,
    )
    .await;

    get_project_retention(State(state), auth, Path(project_id)).await
}

pub async fn get_last_cleanup(
    State(state): State<std::sync::Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<RetentionCleanupSummaryResponse> {
    check_permission(
        &state.enforcer,
        &auth.0.role,
        RETENTION_PERMISSION_RESOURCE,
        "read",
    )
    .await?;

    let pool = &state.db;

    let row = sqlx::query(
        "SELECT details FROM audit_logs \
         WHERE action = 'retention_cleanup_completed' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(log_internal_err(
        "internal_error",
        "Failed to load last cleanup summary",
    ))?;

    let last_cleanup = row.and_then(|r| {
        let details: Option<String> = r.get("details");
        details.and_then(|d| serde_json::from_str::<RetentionCleanupSummary>(&d).ok())
    });

    Ok(Json(RetentionCleanupSummaryResponse { last_cleanup }))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::store::test_db::TestDaemon;

    const INSTANCE: &str = "/v1/settings/retention";
    const APP: &str = "/v1/projects/p1/retention";

    /// Two apps. Everyone but `outsider` is on p1; `outsider` runs p2.
    async fn daemon() -> TestDaemon {
        TestDaemon::start_with_setup(
            &[
                "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
                 VALUES ('admin', 'a@example.com', 'a', 'admin', 0, 0), \
                        ('maintainer', 'm@example.com', 'm', 'developer', 0, 0), \
                        ('developer', 'd@example.com', 'd', 'developer', 0, 0), \
                        ('viewer', 'v@example.com', 'v', 'developer', 0, 0), \
                        ('qa', 'q@example.com', 'q', 'qa_viewer', 0, 0), \
                        ('outsider', 'o@example.com', 'o', 'developer', 0, 0)",
                "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
                 VALUES ('p1', 'Kite', 'admin', 0, 0), ('p2', 'Coin', 'admin', 0, 0)",
                "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
                 VALUES ('m1', 'p1', 'maintainer', 'maintainer', 'admin', 0, 0), \
                        ('m2', 'p1', 'developer', 'developer', 'admin', 0, 0), \
                        ('m3', 'p1', 'viewer', 'viewer', 'admin', 0, 0), \
                        ('m4', 'p1', 'qa', 'maintainer', 'admin', 0, 0), \
                        ('m5', 'p2', 'outsider', 'maintainer', 'admin', 0, 0)",
            ],
            Some(None),
        )
        .await
    }

    async fn call(
        daemon: &TestDaemon,
        user: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let token = daemon.session(user).await;
        daemon.request(method, Some(&token), path, body).await
    }

    fn instance_policy(max_builds: i64) -> Value {
        json!({ "enabled": true, "cleanup_target": "full", "max_builds_per_project": max_builds })
    }

    /// An older release took any number of days, and the web app sends back
    /// what it read.
    #[tokio::test]
    async fn a_stored_limit_over_100_years_can_be_saved_back() {
        let daemon = daemon().await;
        let (status, _) = call(&daemon, "admin", "PUT", INSTANCE, Some(instance_policy(50))).await;
        assert_eq!(status, 200);
        let (status, _) = call(
            &daemon,
            "admin",
            "PUT",
            APP,
            Some(json!({"max_builds_per_project": 20})),
        )
        .await;
        assert_eq!(status, 200);
        sqlx::query("UPDATE retention_policy SET artifact_ttl_days = 40000")
            .execute(&daemon.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE project_retention_overrides SET artifact_ttl_days = 40000")
            .execute(&daemon.pool)
            .await
            .unwrap();
        let (_, instance) = call(&daemon, "admin", "GET", INSTANCE, None).await;
        let (_, app) = call(&daemon, "admin", "GET", APP, None).await;
        let mut failed = Vec::new();
        for (path, body) in [
            (INSTANCE, &instance["policy"]),
            (APP, &app["override_fields"]),
        ] {
            let (status, answer) = call(&daemon, "admin", "PUT", path, Some(body.clone())).await;
            if status != 200 {
                failed.push(format!("{path}: {status} {answer}"));
            }
        }
        assert!(failed.is_empty(), "{failed:#?}");
    }

    #[tokio::test]
    async fn only_who_runs_the_instance_or_the_app_decides_what_cleanup_deletes() {
        let daemon = daemon().await;
        let (status, set) =
            call(&daemon, "admin", "PUT", INSTANCE, Some(instance_policy(50))).await;
        assert_eq!(status, 200, "{set}");
        let own = json!({ "max_builds_per_project": 20 });
        let (status, set) = call(&daemon, "maintainer", "PUT", APP, Some(own)).await;
        assert_eq!(status, 200, "{set}");

        let one = json!({ "enabled": true, "max_builds_per_project": 1 });
        for (user, refusal) in [
            ("developer", 403),
            ("viewer", 403),
            ("qa", 403),
            ("outsider", 404),
        ] {
            for (method, body) in [("PUT", Some(one.clone())), ("DELETE", None)] {
                let (status, _) = call(&daemon, user, method, APP, body).await;
                assert_eq!(status, refusal, "{user} {method}");
            }
        }
        assert_eq!(call(&daemon, "outsider", "GET", APP, None).await.0, 404);
        // Running an app says nothing about the others.
        for (method, path, body) in [
            ("GET", INSTANCE, None),
            ("PUT", INSTANCE, Some(instance_policy(1))),
            ("GET", "/v1/settings/retention/last-cleanup", None),
        ] {
            let (status, _) = call(&daemon, "maintainer", method, path, body).await;
            assert_eq!(status, 403, "{method} {path}");
        }

        let (_, instance) = call(&daemon, "admin", "GET", INSTANCE, None).await;
        assert_eq!(instance["policy"]["max_builds_per_project"], 50);
        let (_, app) = call(&daemon, "viewer", "GET", APP, None).await;
        assert_eq!(app["effective"]["max_builds_per_project"], 20);
    }

    #[tokio::test]
    async fn only_results_a_build_can_end_with_can_be_kept() {
        let daemon = daemon().await;
        let results = json!(["succeeded", "failed", "canceled", "timed_out"]);
        let set = async |keep: Value| {
            let mut instance = instance_policy(50);
            instance["keep_statuses"] = keep.clone();
            let mut answers = Vec::new();
            for (path, body) in [
                (INSTANCE, instance),
                (APP, json!({ "keep_statuses": keep })),
            ] {
                answers.push(call(&daemon, "admin", "PUT", path, Some(body)).await);
            }
            answers
        };
        // `expired` keeps builds that expired before Oore recorded what they
        // had ended with.
        for keep in [json!([]), json!(["expired"]), results.clone()] {
            for (status, answer) in set(keep).await {
                assert_eq!(status, 200, "{answer}");
            }
        }
        for word in ["success", "Succeeded", "running", "Expired", ""] {
            for (status, answer) in set(json!(["failed", word])).await {
                assert_eq!(status, 400, "{word:?}: {answer}");
                assert_eq!(answer["code"], "validation_error");
            }
        }
        let (_, instance) = call(&daemon, "admin", "GET", INSTANCE, None).await;
        assert_eq!(instance["policy"]["keep_statuses"], results);
        let (_, app) = call(&daemon, "admin", "GET", APP, None).await;
        assert_eq!(app["override_fields"]["keep_statuses"], results);

        // What could be stored before: a word that never kept a build, and
        // an age no build reaches. Reading leaves the word out and gives the
        // age as the limit, so that a client can send back what it read, and
        // a word that does keep builds stays.
        for table in ["retention_policy", "project_retention_overrides"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET max_age_days = 40000, \
                 keep_statuses = '[\"success\",\"expired\",\"failed\"]'"
            )))
            .execute(&daemon.pool)
            .await
            .unwrap();
        }
        sqlx::query("UPDATE retention_policy SET artifact_ttl_days = 40000")
            .execute(&daemon.pool)
            .await
            .unwrap();
        let kept = json!(["expired", "failed"]);
        let (_, instance) = call(&daemon, "admin", "GET", INSTANCE, None).await;
        assert_eq!(instance["policy"]["keep_statuses"], kept);
        assert_eq!(instance["policy"]["max_age_days"], 36_500);
        assert_eq!(instance["policy"]["artifact_ttl_days"], 36_500);
        let (_, app) = call(&daemon, "admin", "GET", APP, None).await;
        for part in ["effective", "override_fields"] {
            assert_eq!(app[part]["keep_statuses"], kept, "{app}");
            assert_eq!(app[part]["max_age_days"], 36_500, "{app}");
        }
        for (path, body) in [
            (INSTANCE, &instance["policy"]),
            (APP, &app["override_fields"]),
        ] {
            let (status, answer) = call(&daemon, "admin", "PUT", path, Some(body.clone())).await;
            assert_eq!(status, 200, "{answer}");
        }
    }

    #[tokio::test]
    async fn a_limit_that_would_delete_everything_is_refused() {
        let daemon = daemon().await;
        call(&daemon, "admin", "PUT", INSTANCE, Some(instance_policy(50))).await;
        for field in [
            "max_age_days",
            "max_builds_per_project",
            "max_artifact_size_bytes",
            "artifact_ttl_days",
        ] {
            for limit in [0, -1] {
                let mut instance = instance_policy(50);
                instance[field] = json!(limit);
                let app = json!({ "enabled": true, field: limit });
                for (path, body) in [(INSTANCE, instance), (APP, app)] {
                    let (status, error) = call(&daemon, "admin", "PUT", path, Some(body)).await;
                    assert_eq!(status, 400, "{path} {field}={limit}");
                    assert_eq!(error["code"], "validation_error");
                }
            }
        }
        // Later than any build could be from: no limit at all by mistake.
        for field in ["max_age_days", "artifact_ttl_days"] {
            for (days, accepted) in [(36_500, 200), (36_501, 400), (i64::MAX, 400)] {
                let mut instance = instance_policy(50);
                instance[field] = json!(days);
                let app = json!({ field: days });
                for (path, body) in [(INSTANCE, instance), (APP, app)] {
                    let (status, answer) = call(&daemon, "admin", "PUT", path, Some(body)).await;
                    assert_eq!(status, accepted, "{path} {field}={days}: {answer}");
                    if accepted == 400 {
                        assert_eq!(answer["code"], "validation_error");
                    }
                }
            }
        }
        call(&daemon, "admin", "DELETE", APP, None).await;
        call(&daemon, "admin", "PUT", INSTANCE, Some(instance_policy(50))).await;
        // The cleanup would run without a pause.
        let mut tight = instance_policy(50);
        tight["cleanup_interval_secs"] = json!(0);
        let (status, _) = call(&daemon, "admin", "PUT", INSTANCE, Some(tight)).await;
        assert_eq!(status, 400);

        let (_, app) = call(&daemon, "admin", "GET", APP, None).await;
        assert_eq!(app["has_override"], false);
        assert_eq!(app["effective"]["max_builds_per_project"], 50);
        assert_eq!(app["effective"]["max_age_days"], Value::Null);
    }
}
