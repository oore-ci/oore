use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use oore_contract::{
    ApprovalPolicy, Build, BuildApproval, BuildApprovalRequest, BuildApprovalResponse,
    BuildApprovalState, BuildChangelogPreviewResponse, BuildContext, BuildDetailResponse,
    BuildEvent, BuildPlatform, BuildReference, BuildReleaseOutcome, BuildStatus,
    CancelBuildResponse, ConcurrencyPolicy, CreateBuildRequest, CreateBuildResponse,
    DEFAULT_BUILD_TIMEOUT_MINUTES, ListBuildActorsResponse, ListBuildsResponse,
    PipelineExecutionConfig, RepositoryConfig, RerunBuildResponse, RunnerPolicyBlockReason,
    ScheduleTrigger, TriggerConfig, TriggerEvent, TriggerSpec, build_scheduling_labels,
};
use serde::Deserialize;
use sqlx::Row;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::{
    EffectiveProjectRole, ProjectPermission, check_project_permission, require_project_permission,
    resolve_effective_project_role,
};
use crate::util::{
    ApiFailure, ApiResult, SqliteRowExt, api_err, bad_gateway, bad_request, conflict, forbidden,
    internal_err, is_unique_violation, map_store_error, not_found, now_unix, trim_opt,
};

const REDACTED_ENV_VALUE: &str = "[REDACTED]";

pub(crate) fn row_to_build(row: &sqlx::sqlite::SqliteRow) -> Build {
    let config_snapshot: serde_json::Value =
        serde_json::from_str(&row.get::<String, _>("config_snapshot"))
            .unwrap_or_else(|_| serde_json::json!({}));

    let step_results = row
        .get::<Option<String>, _>("step_results")
        .and_then(|s| serde_json::from_str(&s).ok());
    let context = BuildContext {
        project_name: row.try_get("project_name").ok(),
        repository_id: row.try_get("repository_id").ok(),
        project_avatar_url: row.try_get("project_avatar_url").ok(),
        repository_full_name: row.try_get("repository_full_name").ok(),
        repository_provider: row.try_get("repository_provider").ok(),
        repository_host_url: row.try_get("repository_host_url").ok(),
        pipeline_name: row.try_get("pipeline_name").ok(),
        runner_name: row.try_get("runner_name").ok(),
    };
    let context = (context != BuildContext::default()).then_some(context);

    let approval = row
        .opt_parsed::<BuildApprovalState>("approval_state")
        .map(|state| BuildApproval {
            state,
            requested_at: row.opt::<i64>("approval_requested_at").unwrap_or_default(),
            decided_by: row.opt("approval_decided_by"),
            decided_at: row.opt("approval_decided_at"),
            reason: row.opt("approval_reason"),
            can_decide: None,
        });

    let release_outcome = row
        .opt::<String>("release_states")
        .and_then(|states| BuildReleaseOutcome::from_state_list(&states));

    Build {
        release_outcome,
        id: row.get("id"),
        project_id: row.get("project_id"),
        pipeline_id: row.get("pipeline_id"),
        build_number: row.get("build_number"),
        status: row.get("status"),
        runner_policy_block_reason: row.opt_parsed("runner_policy_block_reason"),
        trigger_type: row.get("trigger_type"),
        trigger_actor: row.get("trigger_actor"),
        trigger_token_id: row.opt("trigger_token_id"),
        trigger_token_name: row.opt("trigger_token_name"),
        trigger_event: row.get("trigger_event"),
        trigger_ref: row.get("trigger_ref"),
        commit_sha: row.get("commit_sha"),
        branch: row.get("branch"),
        commit_title: row.opt("commit_title"),
        commit_author: row.opt("commit_author"),
        version_name: row.opt("version_name"),
        version_code: row.opt("version_code"),
        superseded_by: row
            .opt::<String>("superseded_by_build_id")
            .zip(row.opt::<i64>("superseded_by_build_number"))
            .map(|(id, build_number)| BuildReference { id, build_number }),
        changelog: row.get("changelog"),
        store_notes: row.opt("store_notes"),
        source_build_id: row.get("source_build_id"),
        retry_steps: crate::step_retry::retry_steps_from_snapshot(&config_snapshot),
        approval,
        workflow: snapshot_workflow(&config_snapshot),
        rehearsal: snapshot_rehearsal(&config_snapshot),
        config_snapshot,
        runner_id: row.get("runner_id"),
        context,
        step_results,
        exit_code: row.get("exit_code"),
        queued_at: row.get("queued_at"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

fn row_to_redacted_build(row: &sqlx::sqlite::SqliteRow) -> Build {
    redact_env_values(row_to_build(row))
}

/// Hide the environment values set on the pipeline, for API answers.
fn redact_env_values(mut build: Build) -> Build {
    if let Some(entries) = build
        .config_snapshot
        .pointer_mut("/ui_execution_config/env")
        .and_then(serde_json::Value::as_array_mut)
    {
        for entry in entries {
            if let Some(value) = entry.get_mut("value") {
                *value = serde_json::Value::String(REDACTED_ENV_VALUE.to_string());
            }
        }
    }
    build
}

async fn runner_policy_block_reason_for_project(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> Result<Option<RunnerPolicyBlockReason>, ApiFailure> {
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT CASE \
           WHEN COALESCE(pref.direct_macos_runner_paused, 0) = 1 THEN 'instance_paused' \
           WHEN r.id IS NULL THEN 'repository_unavailable' \
           ELSE NULL \
         END \
         FROM projects p \
         LEFT JOIN integration_repositories r ON r.id = p.repository_id \
         LEFT JOIN instance_preferences pref ON pref.id = 1 \
         WHERE p.id = ?1",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await
    .map_err(map_store_error("Failed to derive runner policy status"))?;

    Ok(reason.and_then(|value| value.parse().ok()))
}

fn row_to_build_event(row: &sqlx::sqlite::SqliteRow) -> BuildEvent {
    BuildEvent {
        id: row.get("id"),
        build_id: row.get("build_id"),
        from_status: row.get("from_status"),
        to_status: row.get("to_status"),
        actor: row.get("actor"),
        reason: row.get("reason"),
        created_at: row.get("created_at"),
    }
}

async fn record_build_event<'e, E>(
    executor: E,
    build_id: &str,
    from_status: Option<&str>,
    to_status: &str,
    actor: Option<&str>,
    reason: Option<&str>,
    created_at: i64,
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "INSERT INTO build_events (id, build_id, from_status, to_status, actor, reason, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(build_id)
    .bind(from_status)
    .bind(to_status)
    .bind(actor)
    .bind(reason)
    .bind(created_at)
    .execute(executor)
    .await?;
    Ok(())
}

pub(crate) async fn fetch_build_events(
    pool: &sqlx::SqlitePool,
    build_id: &str,
) -> Result<Vec<BuildEvent>, ApiFailure> {
    let event_rows =
        sqlx::query("SELECT * FROM build_events WHERE build_id = ?1 ORDER BY created_at, rowid")
            .bind(build_id)
            .fetch_all(pool)
            .await
            .map_err(map_store_error("Failed to fetch build events"))?;

    Ok(event_rows.iter().map(row_to_build_event).collect())
}

/// Transition a build to a new status with optimistic locking.
///
/// Uses `WHERE status = ?` in the UPDATE to prevent concurrent transitions.
/// Returns the updated build or 409 Conflict if the transition is invalid.
pub async fn transition_build(
    pool: &sqlx::SqlitePool,
    build_id: &str,
    target_status: BuildStatus,
    actor: Option<&str>,
    reason: Option<&str>,
) -> Result<Build, ApiFailure> {
    transition_build_with_results(pool, build_id, None, target_status, actor, reason, None).await
}

/// One runner's hold on a build. Each claim has its own signing grant, so a
/// build that was requeued and claimed again no longer matches, even when the
/// same runner has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuildClaim {
    runner_id: Option<String>,
    signing_token_hash: Option<String>,
}

impl BuildClaim {
    /// Reads the claim from a `builds` row with both columns selected.
    pub(crate) fn from_row(row: &sqlx::sqlite::SqliteRow) -> Self {
        Self {
            runner_id: row.get("runner_id"),
            signing_token_hash: row.get("signing_token_hash"),
        }
    }

    pub(crate) fn is_held_by(&self, runner_id: &str) -> bool {
        self.runner_id.as_deref() == Some(runner_id)
    }
}

/// Step results and exit code a runner reports with a status change.
pub(crate) struct RunnerResults<'a> {
    pub step_results: Option<&'a str>,
    pub exit_code: Option<i32>,
    /// The size budgets the build's `.oore.yaml` sets, as a JSON array, once
    /// the runner planned the build. Stored in the config snapshot as
    /// `file_size_budgets`; an empty array removes it.
    pub file_size_budgets: Option<&'a str>,
}

/// [`transition_build`], also storing the runner's results. The status
/// change, its build event and the results commit together or not at all.
///
/// With `claim`, the change is refused once the build is no longer held under
/// it. Reporting `running` again under the same claim succeeds and changes
/// nothing, because a runner repeats the report when it never got the answer.
pub(crate) async fn transition_build_with_results(
    pool: &sqlx::SqlitePool,
    build_id: &str,
    claim: Option<&BuildClaim>,
    target_status: BuildStatus,
    actor: Option<&str>,
    reason: Option<&str>,
    results: Option<RunnerResults<'_>>,
) -> Result<Build, ApiFailure> {
    let store_error = |message: &'static str| {
        move |e: sqlx::Error| {
            error!(error = %e, build_id = %build_id, "{message}");
            internal_err("store_error", message)
        }
    };

    let row = sqlx::query("SELECT * FROM builds WHERE id = ?1")
        .bind(build_id)
        .fetch_optional(pool)
        .await
        .map_err(store_error("Failed to fetch build"))?
        .ok_or_else(|| not_found("not_found", "Build not found"))?;

    let current_status_str: String = row.get("status");
    let current_status = current_status_str.parse::<BuildStatus>().map_err(|_| {
        internal_err(
            "invalid_status",
            format!("Build has invalid status: {current_status_str}"),
        )
    })?;

    let held = BuildClaim::from_row(&row);
    if let Some(claim) = claim {
        if held != *claim {
            return Err(conflict(
                "concurrent_modification",
                "Build is no longer held under this claim",
            ));
        }
        if current_status == BuildStatus::Running && target_status == BuildStatus::Running {
            return Ok(row_to_build(&row));
        }
    }

    if !current_status.can_transition_to(target_status) {
        return Err(conflict(
            "invalid_transition",
            format!(
                "Cannot transition from {} to {}",
                current_status, target_status
            ),
        ));
    }

    let now = now_unix();
    let target_str = target_status.to_string();

    // Set timing fields for specific transitions
    let started_at_update = if target_status == BuildStatus::Running {
        "started_at = ?4,"
    } else {
        ""
    };
    let finished_at_update = if target_status.is_terminal() && !current_status.is_terminal() {
        "finished_at = ?4,"
    } else {
        ""
    };
    let runner_revoke_update =
        if target_status.is_terminal() || target_status == BuildStatus::Queued {
            "runner_id = NULL, signing_token_hash = NULL,"
        } else {
            ""
        };

    // Optimistic locking: the status and the claim must still be the ones read
    // above, or a late report could change another runner's build.
    let query = format!(
        "UPDATE builds SET status = ?1, {started_at_update} {finished_at_update} {runner_revoke_update} updated_at = ?4 \
         WHERE id = ?2 AND status = ?3 AND runner_id IS ?5 AND signing_token_hash IS ?6"
    );

    // The UPDATE is the transaction's first statement, so SQLite takes the
    // write lock against the latest snapshot.
    let mut tx = pool
        .begin()
        .await
        .map_err(store_error("Failed to update build"))?;
    let result = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(&target_str)
        .bind(build_id)
        .bind(&current_status_str)
        .bind(now)
        .bind(&held.runner_id)
        .bind(&held.signing_token_hash)
        .execute(&mut *tx)
        .await
        .map_err(store_error("Failed to update build"))?;

    if result.rows_affected() == 0 {
        return Err(conflict(
            "concurrent_modification",
            "Build status was modified concurrently",
        ));
    }

    if let Some(results) = results {
        sqlx::query("UPDATE builds SET step_results = ?1, exit_code = ?2 WHERE id = ?3")
            .bind(results.step_results)
            .bind(results.exit_code)
            .bind(build_id)
            .execute(&mut *tx)
            .await
            .map_err(store_error("Failed to persist step results"))?;
        if let Some(budgets) = results.file_size_budgets {
            sqlx::query(
                "UPDATE builds SET config_snapshot = CASE \
                     WHEN json_array_length(?1) > 0 \
                     THEN json_set(config_snapshot, '$.file_size_budgets', json(?1)) \
                     ELSE json_remove(config_snapshot, '$.file_size_budgets') END \
                 WHERE id = ?2 AND json_valid(config_snapshot)",
            )
            .bind(budgets)
            .bind(build_id)
            .execute(&mut *tx)
            .await
            .map_err(store_error("Failed to persist size budgets"))?;
        }
    }

    record_build_event(
        &mut *tx,
        build_id,
        Some(&current_status_str),
        &target_str,
        actor,
        reason,
        now,
    )
    .await
    .map_err(store_error("Failed to record build event"))?;

    let updated_row = sqlx::query("SELECT * FROM builds WHERE id = ?1")
        .bind(build_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_error("Failed to reload build"))?;

    tx.commit()
        .await
        .map_err(store_error("Failed to update build"))?;
    if target_status.is_terminal() || target_status == BuildStatus::Queued {
        crate::runners::wake_held_claims();
    }

    Ok(row_to_build(&updated_row))
}

/// Parsed configuration fields shared across manual, webhook, and scheduled build creation.
struct PipelineBuildConfig {
    config_path: String,
    execution_config: PipelineExecutionConfig,
    concurrency: ConcurrencyPolicy,
    timeout_minutes: u32,
    approval_policy: ApprovalPolicy,
    workflow: Option<String>,
}

impl PipelineBuildConfig {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Self {
        let execution_config_json: String = row.get("execution_config");
        let concurrency_json: String = row.get("concurrency");
        let (timeout_minutes, approval_policy) = pipeline_gates(row);
        Self {
            config_path: row.get("config_path"),
            execution_config: parse_execution_config(&execution_config_json),
            concurrency: serde_json::from_str(&concurrency_json).unwrap_or_default(),
            timeout_minutes,
            approval_policy,
            workflow: row.opt("workflow"),
        }
    }
}

/// Create a config snapshot capturing pipeline config at build creation time.
fn create_config_snapshot(
    pipeline_config_path: &str,
    ui_execution_config: &PipelineExecutionConfig,
    timeout_minutes: u32,
    trigger_type: &str,
    commit_sha: Option<&str>,
    branch: Option<&str>,
    source: (&str, &str),
) -> serde_json::Value {
    let (repository_id, repo_url) = source;
    serde_json::json!({
        "snapshot_version": 2,
        "config_resolution_policy": "file_first_ui_fallback",
        "config_path": pipeline_config_path,
        // Runners before the config path was always explicit try
        // `.oore.yaml` then `.oore.yml` only when this is false.
        "config_path_explicit": pipeline_config_path.trim() != ".oore.yaml",
        "ui_execution_config": ui_execution_config,
        "artifact_patterns": ui_execution_config.artifact_patterns,
        "runs_on": build_scheduling_labels(ui_execution_config),
        "trigger_type": trigger_type,
        "timeout_secs": i64::from(timeout_minutes) * 60,
        "commit_sha": commit_sha,
        "branch": branch,
        "repo_url": repo_url,
        "repository_id": repository_id,
        "captured_at": now_unix(),
    })
}

/// A build that asked for no machine waits for a Mac, which never comes where
/// every builder runs Linux. There it goes to Linux with what Linux builds,
/// Android, and the snapshot's `platform_note` says what was left out. A
/// Flutter app with an `ios` folder builds on a Linux-only Oore this way.
async fn settle_for_linux(
    pool: &sqlx::SqlitePool,
    snapshot: &mut serde_json::Value,
    config: &PipelineExecutionConfig,
) -> sqlx::Result<()> {
    let selected: Option<Vec<BuildPlatform>> = snapshot
        .get("selected_platforms")
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let platforms = selected.as_deref().unwrap_or(&config.platforms);
    if !config.runs_on.is_empty()
        || !platforms.contains(&BuildPlatform::Android)
        || oore_contract::needs_macos_host(&[], config.isolation)
    {
        return Ok(());
    }
    let (macs, linux) = registered_hosts(pool).await?;
    if macs > 0 || linux == 0 {
        if macs == 0 {
            // The first runner to join decides, as if it had been here.
            snapshot[ANY_RUNNER] = serde_json::json!(true);
        }
        return Ok(());
    }
    snapshot["runs_on"] = serde_json::json!(["linux"]);
    let left_out: Vec<BuildPlatform> = platforms
        .iter()
        .filter(|platform| **platform != BuildPlatform::Android)
        .cloned()
        .collect();
    // Also when the pipeline knows of Android alone: the file at this commit
    // may have gained an iOS target since, and the runner would refuse it.
    snapshot["selected_platforms"] = serde_json::json!([BuildPlatform::Android]);
    if !left_out.is_empty() {
        let titles: Vec<&str> = left_out
            .iter()
            .map(oore_contract::pipeline_config::platform_title)
            .collect();
        snapshot["platform_note"] = serde_json::json!(format!(
            "Android only: {} needs a Mac runner, and none is connected. Add one in Settings > Runners to build it",
            titles.join(" and ")
        ));
        snapshot["left_out_platforms"] = serde_json::json!(left_out);
    }
    Ok(())
}

/// How many Mac and Linux runners are registered, connected or not.
async fn registered_hosts(pool: &sqlx::SqlitePool) -> sqlx::Result<(i64, i64)> {
    sqlx::query_as(
        "SELECT COALESCE(SUM(EXISTS (SELECT 1 FROM json_each(labels) WHERE value = 'macos')), 0), \
                COALESCE(SUM(EXISTS (SELECT 1 FROM json_each(labels) WHERE value = 'linux')), 0) \
         FROM runners",
    )
    .fetch_one(pool)
    .await
}

/// The snapshot key of a build queued while no runner was registered.
const ANY_RUNNER: &str = "queued_without_runners";

/// Lets a registered Mac decide for the builds queued before any runner was:
/// they wait for a Mac from here on, also while it is registered again.
pub(crate) async fn let_a_mac_decide(connection: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    let flag = format!("$.{ANY_RUNNER}");
    sqlx::query(
        "UPDATE builds SET config_snapshot = json_remove(config_snapshot, ?1) \
         WHERE status = 'queued' AND json_valid(config_snapshot) \
           AND json_extract(config_snapshot, ?1) \
           AND EXISTS (SELECT 1 FROM runners, json_each(runners.labels) WHERE value = 'macos')",
    )
    .bind(flag)
    .execute(connection)
    .await?;
    Ok(())
}

/// Settles the builds that wait for a Mac again, for a Linux runner that asks
/// for work while no Mac is registered: they were queued before it joined, or
/// the last Mac was removed since. Otherwise they wait for good.
///
/// A build that would lose a platform moves only if no runner was registered
/// when it was queued. One queued while there was a Mac keeps waiting for a
/// Mac, which may just be on its way back.
pub(crate) async fn settle_waiting_builds(
    pool: &sqlx::SqlitePool,
    runner_id: &str,
) -> sqlx::Result<()> {
    let waiting: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, config_snapshot FROM builds \
         WHERE status = 'queued' AND json_valid(config_snapshot) \
           AND (approval_state IS NULL OR approval_state != 'pending') \
           AND json_extract(config_snapshot, '$.runs_on') = '[\"macos\"]' \
           AND EXISTS (SELECT 1 FROM runners, json_each(runners.labels) \
                       WHERE runners.id = ?1 AND value = 'linux') \
           AND NOT EXISTS (SELECT 1 FROM runners, json_each(runners.labels) \
                           WHERE value = 'macos')",
    )
    .bind(runner_id)
    .fetch_all(pool)
    .await?;
    for (build_id, raw) in waiting {
        let Ok(mut snapshot) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(config) = snapshot
            .get("ui_execution_config")
            .and_then(|config| serde_json::from_value(config.clone()).ok())
        else {
            continue;
        };
        let without_runners = snapshot
            .as_object_mut()
            .and_then(|snapshot| snapshot.remove(ANY_RUNNER))
            .is_some();
        settle_for_linux(pool, &mut snapshot, &config).await?;
        let moved = snapshot["runs_on"] == serde_json::json!(["linux"]);
        if !moved || (!without_runners && snapshot.get("left_out_platforms").is_some()) {
            continue;
        }
        let reason = with_platform_note(
            "Moved to a Linux runner: no Mac runner is connected",
            &snapshot,
        );
        let now = now_unix();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        // Unless it was canceled, or settled for another runner, meanwhile.
        let settled = sqlx::query(
            "UPDATE builds SET config_snapshot = ?1, updated_at = ?2 \
             WHERE id = ?3 AND status = 'queued' AND config_snapshot = ?4",
        )
        .bind(snapshot.to_string())
        .bind(now)
        .bind(&build_id)
        .bind(&raw)
        .execute(&mut *tx)
        .await?;
        if settled.rows_affected() == 1 {
            record_build_event(
                &mut *tx,
                &build_id,
                Some("queued"),
                "queued",
                Some("system"),
                Some(&reason),
                now,
            )
            .await?;
            info!(build_id, "a build that waited for a Mac goes to Linux");
        }
        tx.commit().await?;
    }
    Ok(())
}

/// What `settle_for_linux` left out of a build, for its first event.
fn with_platform_note(reason: &str, snapshot: &serde_json::Value) -> String {
    match snapshot.get("platform_note").and_then(|note| note.as_str()) {
        Some(note) => format!("{reason}. {note}"),
        None => reason.to_string(),
    }
}

/// Record the pipeline's v2 workflow, which the runner plans. Pipelines
/// without one keep the snapshot they always had.
fn set_snapshot_workflow_name(snapshot: &mut serde_json::Value, workflow: Option<&str>) {
    if let Some(workflow) = workflow {
        snapshot["workflow"] = serde_json::json!(workflow);
    }
}

/// Whether a build is a release rehearsal, as its snapshot records it.
pub(crate) fn snapshot_rehearsal(snapshot: &serde_json::Value) -> bool {
    snapshot
        .get("rehearsal")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// The workflow a build plans, as its snapshot records it.
fn snapshot_workflow(snapshot: &serde_json::Value) -> Option<String> {
    snapshot
        .get("workflow")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn validate_selected_platforms(
    requested: Option<Vec<BuildPlatform>>,
    configured: &[BuildPlatform],
) -> Result<Option<Vec<BuildPlatform>>, ApiFailure> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    if requested.is_empty() {
        return Err(bad_request(
            "invalid_input",
            "Select at least one platform for this build.",
        ));
    }

    let selected: Vec<BuildPlatform> = configured
        .iter()
        .filter(|platform| requested.contains(platform))
        .cloned()
        .collect();
    let has_duplicate = requested
        .iter()
        .enumerate()
        .any(|(index, platform)| requested[..index].contains(platform));
    if has_duplicate || selected.len() != requested.len() {
        return Err(bad_request(
            "invalid_input",
            "Selected platforms must be unique and configured on this pipeline.",
        ));
    }

    Ok(Some(selected))
}

fn parse_execution_config(raw: &str) -> PipelineExecutionConfig {
    serde_json::from_str(raw).unwrap_or_default()
}

/// Timeout and approval policy from a `pipelines` row.
fn pipeline_gates(row: &sqlx::sqlite::SqliteRow) -> (u32, ApprovalPolicy) {
    let timeout_minutes = u32::try_from(row.get::<i64, _>("timeout_minutes"))
        .ok()
        .filter(|minutes| *minutes > 0)
        .unwrap_or(DEFAULT_BUILD_TIMEOUT_MINUTES);
    let approval =
        serde_json::from_str(&row.get::<String, _>("approval_policy")).unwrap_or_default();
    (timeout_minutes, approval)
}

fn initial_event_reason(reason: &str, approval_required: bool) -> String {
    if approval_required {
        format!("{reason}; waiting for approval")
    } else {
        reason.to_string()
    }
}

/// Resolve workflow signing/publish binding for an unattended (webhook or scheduled)
/// build, recording any unsatisfiable library reference into the snapshot so the build
/// still queues and fails with that explanation at signing time.
#[allow(clippy::too_many_arguments)]
async fn snapshot_for_unattended_build(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    pipeline_id: &str,
    pipeline: &PipelineBuildConfig,
    file: Option<&RepositoryConfig>,
    workflow: Option<&str>,
    trigger_type: &str,
    approval_event: &str,
    commit_sha: Option<&str>,
    branch: Option<&str>,
    source: (&str, &str),
) -> (serde_json::Value, bool) {
    let (binding, binding_error) =
        match workflow_binding(pool, project_id, pipeline_id, file, workflow, None).await {
            Ok(binding) => (binding, None),
            Err(unresolved) => (*unresolved.binding, Some(unresolved.message)),
        };
    let approval_required = binding
        .approval_required
        .unwrap_or_else(|| pipeline.approval_policy.applies_to(approval_event));
    let mut config_snapshot = create_config_snapshot(
        &pipeline.config_path,
        &pipeline.execution_config,
        pipeline.timeout_minutes,
        trigger_type,
        commit_sha,
        branch,
        source,
    );
    set_snapshot_workflow_name(&mut config_snapshot, workflow);
    binding.write_to(&mut config_snapshot);
    if let Err(error) =
        settle_for_linux(pool, &mut config_snapshot, &pipeline.execution_config).await
    {
        warn!(%error, "failed to look for Linux runners");
    }
    if let Some(message) = &binding_error {
        config_snapshot["signing_error"] = serde_json::json!(message);
    }
    (config_snapshot, approval_required)
}

/// Announces a build that was just queued: to its approvers when it waits
/// for approval, and to runners that hold a claim.
async fn announce_queued_build(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    build_id: &str,
    actor_user_id: Option<&str>,
    approval_required: bool,
) {
    if approval_required {
        announce_pending_approval(pool, encryption_key, build_id, actor_user_id).await;
    }
    crate::runners::wake_held_claims();
}

/// Audit and notify that a new build is waiting for approval.
async fn announce_pending_approval(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    build_id: &str,
    actor_user_id: Option<&str>,
) {
    let details = serde_json::json!({ "build_id": build_id }).to_string();
    crate::store::audit_event(
        pool,
        actor_user_id,
        "build_approval_requested",
        "build",
        Some(build_id),
        Some(&details),
    )
    .await;
    let pool = pool.clone();
    let encryption_key = encryption_key.to_vec();
    let build_id = build_id.to_string();
    tokio::spawn(async move {
        if let Err(error) = crate::notification_dispatch::dispatch_build_approval_needed(
            &pool,
            &encryption_key,
            &build_id,
        )
        .await
        {
            error!(%error, %build_id, "approval notification dispatch error");
        }
    });
}

/// Clone URL of a linked repository, or `None` when it cannot be resolved.
async fn resolve_repository_clone_url(
    pool: &sqlx::SqlitePool,
    repository_id: &str,
) -> Result<Option<String>, ApiFailure> {
    let repo_url: Option<String> = sqlx::query_scalar(
        "SELECT CASE \
            WHEN i.provider = 'local_git' THEN r.html_url \
            ELSE i.host_url || '/' || r.full_name || '.git' \
         END \
         FROM integration_repositories r \
         JOIN integration_installations inst ON inst.id = r.installation_id \
         JOIN integrations i ON i.id = inst.integration_id \
         WHERE r.id = ?1",
    )
    .bind(repository_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to resolve project source"))?;
    Ok(trim_opt(repo_url))
}

/// A build as API answers show it, without environment values.
async fn load_build_row(pool: &sqlx::SqlitePool, build_id: &str) -> Result<Build, ApiFailure> {
    let row = sqlx::query("SELECT * FROM builds WHERE id = ?1")
        .bind(build_id)
        .fetch_one(pool)
        .await
        .map_err(map_store_error("Failed to reload build"))?;
    Ok(row_to_redacted_build(&row))
}

async fn fetch_build_project_id(
    pool: &sqlx::SqlitePool,
    build_id: &str,
) -> Result<String, ApiFailure> {
    sqlx::query_scalar("SELECT project_id FROM builds WHERE id = ?1")
        .bind(build_id)
        .fetch_optional(pool)
        .await
        .map_err(map_store_error("Failed to fetch build"))?
        .ok_or_else(|| not_found("not_found", "Build not found"))
}

/// Maximum number of retry attempts for build inserts.
///
/// Concurrent webhook bursts can cause both SQLITE_BUSY and UNIQUE violations
/// on the atomic `build_number` subquery, so we allow enough retries to absorb
/// realistic burst sizes (up to ~10 concurrent inserts per project).
const BUILD_INSERT_MAX_RETRIES: u32 = 10;

/// Insert a build row with retry on SQLITE_BUSY or UNIQUE constraint violations.
///
/// Retries up to `BUILD_INSERT_MAX_RETRIES` times with exponential backoff.
async fn insert_build_with_retry(
    pool: &sqlx::SqlitePool,
    binds: &BuildInsertBinds<'_>,
) -> Result<bool, ApiFailure> {
    for attempt in 1..=BUILD_INSERT_MAX_RETRIES {
        match execute_build_insert(pool, binds).await {
            Ok(inserted) => return Ok(inserted),
            Err(e) => {
                let is_retryable = is_sqlite_busy(&e) || is_unique_violation(&e);
                if is_retryable && attempt < BUILD_INSERT_MAX_RETRIES {
                    warn!(attempt = attempt, error = %e, "retryable SQLite error on build insert, retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(10 * attempt as u64)).await;
                    continue;
                }
                error!(error = %e, "failed to create build after {} attempts", attempt);
                return Err(internal_err("store_error", "Failed to create build"));
            }
        }
    }
    unreachable!()
}

/// Check if an sqlx error is SQLITE_BUSY (error code 5).
fn is_sqlite_busy(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if db.code().as_deref() == Some("5"))
}

/// Bind values for build INSERT statements.
struct BuildInsertBinds<'a> {
    build_id: &'a str,
    project_id: &'a str,
    pipeline_id: &'a str,
    actor: Option<&'a str>,
    event_type: Option<&'a str>,
    trigger_ref: Option<&'a str>,
    commit_sha: Option<&'a str>,
    branch: Option<&'a str>,
    changelog: Option<&'a str>,
    config_snapshot: &'a str,
    webhook_id: Option<&'a str>,
    now: i64,
    trigger_type: &'a str,
    source_build_id: Option<&'a str>,
    cancel_previous: bool,
    /// Hold the build for a maintainer's approval before runners see it.
    approval_required: bool,
    /// Why the build was queued, for its first event.
    queued_reason: &'a str,
}

async fn execute_build_insert(
    pool: &sqlx::SqlitePool,
    b: &BuildInsertBinds<'_>,
) -> Result<bool, sqlx::Error> {
    let token_grant = crate::session::current_grant();
    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, \
         trigger_type, trigger_actor, trigger_event, trigger_ref, commit_sha, branch, \
         changelog, config_snapshot, webhook_id, source_build_id, queued_at, created_at, updated_at, \
         approval_state, approval_requested_at, trigger_token_id, trigger_token_name) \
         SELECT ?1, ?2, ?3, \
                (SELECT COALESCE(MAX(build_number), 0) + 1 FROM builds WHERE project_id = ?2), \
                'queued', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14, ?14, \
                CASE WHEN ?15 THEN 'pending' END, CASE WHEN ?15 THEN ?14 END, ?16, ?17 \
         WHERE EXISTS ( \
           SELECT 1 FROM projects p \
           JOIN integration_repositories r ON r.id = p.repository_id \
           WHERE p.id = ?2 \
             AND p.repository_id = json_extract(?11, '$.repository_id') \
         ) \
         AND NOT EXISTS ( \
           SELECT 1 FROM builds other, json_each(other.config_snapshot, '$.retry_steps') step \
           WHERE other.source_build_id = ?13 \
             AND other.status NOT IN ('succeeded', 'failed', 'canceled', 'timed_out', 'expired') \
             AND step.value IN (SELECT value FROM json_each(?11, '$.retry_steps')) \
         )",
    )
    .bind(b.build_id)
    .bind(b.project_id)
    .bind(b.pipeline_id)
    .bind(b.trigger_type)
    .bind(b.actor)
    .bind(b.event_type)
    .bind(b.trigger_ref)
    .bind(b.commit_sha)
    .bind(b.branch)
    .bind(b.changelog)
    .bind(b.config_snapshot)
    .bind(b.webhook_id)
    .bind(b.source_build_id)
    .bind(b.now)
    .bind(b.approval_required)
    // The API token the request signed in with, when it used one.
    .bind(token_grant.as_ref().map(|g| g.id.clone()))
    .bind(token_grant.as_ref().map(|g| g.name.clone()))
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(false);
    }
    // With the build, so a runner that claims it at once cannot put its
    // events before this one, and a build is never without it.
    record_build_event(
        &mut *tx,
        b.build_id,
        None,
        "queued",
        b.actor,
        Some(&initial_event_reason(b.queued_reason, b.approval_required)),
        b.now,
    )
    .await?;

    if let Some(webhook_id) = b.webhook_id {
        let claim = sqlx::query(
            "INSERT INTO webhook_build_claims (webhook_id, pipeline_id, workflow, build_id) \
             VALUES (?1, ?2, COALESCE(json_extract(?4, '$.workflow'), ''), ?3) \
             ON CONFLICT(webhook_id, pipeline_id, workflow) DO NOTHING",
        )
        .bind(webhook_id)
        .bind(b.pipeline_id)
        .bind(b.build_id)
        .bind(b.config_snapshot)
        .execute(&mut *tx)
        .await?;
        if claim.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(false);
        }
    }

    if b.cancel_previous
        && let Some(branch) = b.branch.filter(|value| !value.is_empty())
    {
        const SUPERSEDED_WHERE: &str = "\
             WHERE pipeline_id = ?2 AND branch = ?3 AND id != ?4 \
               AND build_number < (SELECT build_number FROM builds WHERE id = ?4) \
               AND json_extract(config_snapshot, '$.repository_id') = \
                   json_extract(?5, '$.repository_id') \
               AND status NOT IN ('succeeded', 'failed', 'canceled', 'timed_out', 'expired')";

        let canceled = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO build_events \
             (id, build_id, from_status, to_status, actor, reason, created_at) \
             SELECT lower(hex(randomblob(16))), id, status, 'canceled', ?6, \
                    'superseded by new build', ?1 \
             FROM builds {SUPERSEDED_WHERE}"
        )))
        .bind(b.now)
        .bind(b.pipeline_id)
        .bind(branch)
        .bind(b.build_id)
        .bind(b.config_snapshot)
        .bind(b.actor)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE builds \
             SET status = 'canceled', runner_id = NULL, signing_token_hash = NULL, \
                 finished_at = ?1, updated_at = ?1, superseded_by_build_id = ?4, \
                 superseded_by_build_number = (SELECT build_number FROM builds WHERE id = ?4) \
             {SUPERSEDED_WHERE}"
        )))
        .bind(b.now)
        .bind(b.pipeline_id)
        .bind(branch)
        .bind(b.build_id)
        .bind(b.config_snapshot)
        .execute(&mut *tx)
        .await?;

        if canceled > 0 {
            info!(canceled, build_id = %b.build_id, "auto-canceled source-matched superseded builds");
        }
    }

    tx.commit().await?;
    Ok(true)
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListBuildsQuery {
    pub project_id: Option<String>,
    pub pipeline_id: Option<String>,
    pub status: Option<String>,
    pub branch: Option<String>,
    /// Exact `.oore.yaml` version 2 workflow name.
    pub workflow: Option<String>,
    /// Comma-separated trigger kinds: `manual`, `api`, `schedule`, or a
    /// webhook event (`push`, `pull_request`, `tag_push`).
    pub trigger: Option<String>,
    /// Exact `trigger_actor`.
    pub actor: Option<String>,
    /// The full commit SHA, or a prefix of at least 7 hex characters.
    pub commit_sha: Option<String>,
    /// Builds the caller started or of apps the caller pinned.
    pub mine: Option<bool>,
    /// Unix seconds; builds created at or after this time.
    pub created_after: Option<i64>,
    /// Unix seconds; builds created before this time.
    pub created_before: Option<i64>,
    /// Free-text search across build number, branch, commit, app version,
    /// pipeline and project.
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub sort: Option<String>,
    pub direction: Option<String>,
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The `q` filter for `GET /v1/builds`. A number (with or without `#`)
/// matches the build number; any text matches part of the branch, commit
/// title, commit author, pipeline or project name, or the start of the commit
/// or app version. LIKE ignores the case of ASCII letters and compares others
/// as typed, as SQLite's lower() does. Names come from subqueries so the
/// count query needs no joins, and are searched once, not once per build.
fn build_search_condition(query: &str, bind_values: &mut Vec<String>) -> String {
    let needle = query.trim();
    let escaped = escape_like(needle);
    bind_values.push(format!("%{escaped}%"));
    let contains = bind_values.len();
    bind_values.push(format!("{escaped}%"));
    let prefix = bind_values.len();
    let mut clauses = vec![
        format!("builds.commit_title LIKE ?{contains} ESCAPE '\\'"),
        format!("builds.commit_author LIKE ?{contains} ESCAPE '\\'"),
        format!("builds.version_name LIKE ?{prefix} ESCAPE '\\'"),
        format!("lower(COALESCE(builds.branch, '')) LIKE ?{contains} ESCAPE '\\'"),
        format!("lower(COALESCE(builds.commit_sha, '')) LIKE ?{prefix} ESCAPE '\\'"),
        format!(
            "builds.pipeline_id IN \
             (SELECT id FROM pipelines WHERE lower(name) LIKE ?{contains} ESCAPE '\\')"
        ),
        format!(
            "builds.project_id IN \
             (SELECT id FROM projects WHERE lower(name) LIKE ?{contains} ESCAPE '\\')"
        ),
    ];
    let number = needle.trim_prefix('#');
    if number.bytes().all(|b| b.is_ascii_digit())
        && let Ok(number) = number.parse::<u64>()
    {
        bind_values.push(number.to_string());
        clauses.push(format!(
            "CAST(builds.build_number AS TEXT) = ?{}",
            bind_values.len()
        ));
    }
    format!("({})", clauses.join(" OR "))
}

/// Trigger kinds `GET /v1/builds?trigger=` accepts. `manual` is a person,
/// `api` a person's or service account's API token; the rest after `schedule`
/// are webhook events.
const TRIGGER_TYPE_FILTERS: &[&str] = &["manual", "api", "schedule"];
const TRIGGER_EVENT_FILTERS: &[&str] = &["push", "pull_request", "tag_push"];

/// The `trigger_event` values each event filter matches. Webhook builds store
/// the provider's event name: GitHub's `push`/`pull_request`, GitLab's
/// `Push Hook`/`Merge Request Hook`, and `tag_push` for any tag push.
fn trigger_event_aliases(event: &str) -> &'static [&'static str] {
    match event {
        "push" => &["push", "Push Hook"],
        "pull_request" => &["pull_request", "Merge Request Hook"],
        "tag_push" => &["tag_push", "Tag Push Hook"],
        _ => &[],
    }
}
const MAX_ACTOR_FILTER_CHARS: usize = 320;

fn invalid_input(message: &str) -> ApiFailure {
    bad_request("invalid_input", message)
}

/// Restricts builds to projects `viewer` belongs to. `None` sees every build
/// (owners and admins).
fn push_viewer_scope(viewer: Option<&str>, conditions: &mut Vec<String>, binds: &mut Vec<String>) {
    if let Some(user_id) = viewer {
        binds.push(user_id.to_string());
        conditions.push(format!("{VIEWER_SCOPE_PER_BUILD}{})", binds.len()));
    }
}

/// The member check asked once per build: right for a page, which stops after
/// a few rows of an index in date order.
const VIEWER_SCOPE_PER_BUILD: &str = "EXISTS (SELECT 1 FROM project_members pm \
     WHERE pm.project_id = builds.project_id AND pm.user_id = ?";

/// The same builds, found from the viewer's apps: right for a query that
/// reads every matching build, such as a count. For a page it is slower.
const VIEWER_SCOPE_BY_APP: &str = "builds.project_id IN \
     (SELECT pm.project_id FROM project_members pm WHERE pm.user_id = ?";

/// `conditions` for a query that reads every matching build, when nothing
/// but `plain` narrows them. With another filter SQLite starts from that
/// filter's index, and the per-build check is the faster one: a count by
/// date took twice as long from the apps.
fn whole_set_conditions(conditions: &[String], plain: &[&str]) -> Vec<String> {
    let only_scope = conditions.iter().all(|condition| {
        condition.starts_with(VIEWER_SCOPE_PER_BUILD) || plain.contains(&condition.as_str())
    });
    if !only_scope {
        return conditions.to_vec();
    }
    conditions
        .iter()
        .map(
            |condition| match condition.strip_prefix(VIEWER_SCOPE_PER_BUILD) {
                Some(bind) => format!("{VIEWER_SCOPE_BY_APP}{bind}"),
                None => condition.clone(),
            },
        )
        .collect()
}

fn push_eq_filter(
    expr: &str,
    value: Option<&str>,
    conditions: &mut Vec<String>,
    binds: &mut Vec<String>,
) {
    if let Some(val) = value {
        binds.push(val.to_string());
        conditions.push(format!("{expr} = ?{}", binds.len()));
    }
}

/// Splits a comma-separated filter into sorted, unique, non-empty values.
fn split_filter_values(raw: &str) -> Vec<&str> {
    let mut values = raw
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    values.sort_unstable();
    values.dedup();
    values
}

fn placeholders(values: &[&str], binds: &mut Vec<String>) -> String {
    values
        .iter()
        .map(|value| {
            binds.push((*value).to_string());
            format!("?{}", binds.len())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Builds `user_id` started (manual and API builds carry their email) or of
/// apps they pinned.
fn push_mine_scope(
    user_id: &str,
    email: &str,
    conditions: &mut Vec<String>,
    binds: &mut Vec<String>,
) {
    binds.push(email.to_string());
    let email_index = binds.len();
    binds.push(user_id.to_string());
    let user_index = binds.len();
    conditions.push(format!(
        "(builds.trigger_actor = ?{email_index} OR builds.project_id IN \
         (SELECT project_id FROM user_favorite_projects WHERE user_id = ?{user_index}))"
    ));
}

/// WHERE conditions and their bind values for `GET /v1/builds`, scoped to
/// what `viewer` may see. Every filter reads `builds` columns only so the
/// count query needs no joins.
fn build_list_conditions(
    params: &ListBuildsQuery,
    viewer: Option<&str>,
) -> Result<(Vec<String>, Vec<String>), ApiFailure> {
    let mut conditions = Vec::new();
    let mut bind_values: Vec<String> = Vec::new();

    push_viewer_scope(viewer, &mut conditions, &mut bind_values);
    // An API token limited to chosen apps lists only their builds.
    if let Some(limit) = crate::session::current_project_limit_sql("builds.project_id") {
        conditions.push(limit);
    }
    push_eq_filter(
        "builds.project_id",
        params.project_id.as_deref(),
        &mut conditions,
        &mut bind_values,
    );
    push_eq_filter(
        "builds.pipeline_id",
        params.pipeline_id.as_deref(),
        &mut conditions,
        &mut bind_values,
    );
    if let Some(ref status) = params.status {
        let values = split_filter_values(status);
        if values.len() > 9 {
            return Err(invalid_input(
                "status accepts at most 9 comma-separated values",
            ));
        }
        conditions.push(if values.is_empty() {
            "1 = 0".to_string()
        } else {
            format!(
                "builds.status IN ({})",
                placeholders(&values, &mut bind_values)
            )
        });
    }
    push_eq_filter(
        "builds.branch",
        params.branch.as_deref(),
        &mut conditions,
        &mut bind_values,
    );
    if let Some(ref commit_sha) = params.commit_sha {
        let sha = commit_sha.trim().to_ascii_lowercase();
        if sha.len() < 7 || sha.len() > 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid_input(
                "commit_sha must be 7 to 64 hexadecimal characters",
            ));
        }
        bind_values.push(format!("{sha}%"));
        conditions.push(format!(
            "lower(builds.commit_sha) LIKE ?{}",
            bind_values.len()
        ));
    }
    push_eq_filter(
        "json_extract(builds.config_snapshot, '$.workflow')",
        params.workflow.as_deref(),
        &mut conditions,
        &mut bind_values,
    );
    if let Some(ref trigger) = params.trigger {
        let values = split_filter_values(trigger);
        if let Some(unknown) = values.iter().find(|value| {
            !TRIGGER_TYPE_FILTERS.contains(value) && !TRIGGER_EVENT_FILTERS.contains(value)
        }) {
            return Err(invalid_input(&format!(
                "unknown trigger '{unknown}'; use manual, api, schedule, push, pull_request, or tag_push"
            )));
        }
        let (types, events): (Vec<&str>, Vec<&str>) = values
            .into_iter()
            .partition(|value| TRIGGER_TYPE_FILTERS.contains(value));
        let mut clauses = Vec::new();
        if !types.is_empty() {
            // Builds started with an API token are stored as `manual`, with the
            // token beside them.
            let by_token = types.contains(&"api");
            let by_person = types.contains(&"manual");
            let mut stored = types.clone();
            stored.retain(|kind| *kind != "api");
            if by_token && !by_person {
                stored.push("manual");
            }
            let one_kind = match (by_person, by_token) {
                (true, false) => {
                    " AND (builds.trigger_type != 'manual' OR builds.trigger_token_id IS NULL)"
                }
                (false, true) => {
                    " AND (builds.trigger_type != 'manual' OR builds.trigger_token_id IS NOT NULL)"
                }
                _ => "",
            };
            clauses.push(format!(
                "(builds.trigger_type IN ({}){one_kind})",
                placeholders(&stored, &mut bind_values)
            ));
        }
        if !events.is_empty() {
            let stored = events
                .iter()
                .flat_map(|event| trigger_event_aliases(event).iter().copied())
                .collect::<Vec<_>>();
            clauses.push(format!(
                "(builds.trigger_type = 'webhook' AND builds.trigger_event IN ({}))",
                placeholders(&stored, &mut bind_values)
            ));
        }
        conditions.push(if clauses.is_empty() {
            "1 = 0".to_string()
        } else {
            format!("({})", clauses.join(" OR "))
        });
    }
    if let Some(actor) = trim_opt(params.actor.clone()) {
        if actor.chars().count() > MAX_ACTOR_FILTER_CHARS {
            return Err(invalid_input("actor must be at most 320 characters"));
        }
        push_eq_filter(
            "builds.trigger_actor",
            Some(&actor),
            &mut conditions,
            &mut bind_values,
        );
    }
    for (value, name) in [
        (params.created_after, "created_after"),
        (params.created_before, "created_before"),
    ] {
        if value.is_some_and(|seconds| seconds < 0) {
            return Err(invalid_input(&format!("{name} must not be negative")));
        }
    }
    if let (Some(after), Some(before)) = (params.created_after, params.created_before)
        && after >= before
    {
        return Err(invalid_input(
            "created_after must be earlier than created_before",
        ));
    }
    for (value, op) in [(params.created_after, ">="), (params.created_before, "<")] {
        if let Some(ts) = value {
            bind_values.push(ts.to_string());
            conditions.push(format!(
                "builds.created_at {op} CAST(?{} AS INTEGER)",
                bind_values.len()
            ));
        }
    }
    if let Some(q) = trim_opt(params.q.clone()) {
        if q.chars().count() > 200 {
            return Err(invalid_input("q must be at most 200 characters"));
        }
        conditions.push(build_search_condition(&q, &mut bind_values));
    }

    Ok((conditions, bind_values))
}

fn where_sql(conditions: &[String]) -> String {
    if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    }
}

macro_rules! build_detail_select {
    () => {
        "SELECT builds.*, projects.name AS project_name, integration_repositories.id AS repository_id, integration_repositories.avatar_url AS project_avatar_url, \
         integration_repositories.full_name AS repository_full_name, integrations.provider AS repository_provider, \
         integrations.host_url AS repository_host_url, pipelines.name AS pipeline_name, runners.name AS runner_name, \
         CASE \
           WHEN builds.status != 'queued' THEN NULL \
           WHEN integration_repositories.id IS NULL \
             OR json_extract(builds.config_snapshot, '$.repository_id') IS NULL \
             OR json_extract(builds.config_snapshot, '$.repository_id') != projects.repository_id \
             THEN 'repository_unavailable' \
           WHEN COALESCE(instance_preferences.direct_macos_runner_paused, 0) = 1 THEN 'instance_paused' \
           ELSE NULL \
         END AS runner_policy_block_reason, \
         (SELECT GROUP_CONCAT(r.state) FROM releases r WHERE r.build_id = builds.id) AS release_states \
         FROM builds \
         LEFT JOIN projects ON projects.id = builds.project_id \
         LEFT JOIN integration_repositories ON integration_repositories.id = projects.repository_id \
         LEFT JOIN integration_installations ON integration_installations.id = integration_repositories.installation_id \
         LEFT JOIN integrations ON integrations.id = integration_installations.integration_id \
         LEFT JOIN instance_preferences ON instance_preferences.id = 1 \
         LEFT JOIN pipelines ON pipelines.id = builds.pipeline_id \
         LEFT JOIN runners ON runners.id = COALESCE(builds.runner_id, CASE WHEN builds.status != 'queued' THEN builds.ran_on_runner_id END)"
    };
}

/// The `GET /v1/builds` page query: `bind_count` filter values, then the
/// limit and offset.
fn build_list_query(where_clause: &str, order_by: &str, bind_count: usize) -> String {
    let select = build_detail_select!();
    format!(
        "{select} {where_clause} ORDER BY {order_by} LIMIT ?{} OFFSET ?{}",
        bind_count + 1,
        bind_count + 2
    )
}

/// The condition of the page indexes (migrations 125 and 132). It holds for
/// every build.
const PAGE_INDEX_CONDITION: &str = "builds.created_at >= 0";

/// Whether the list should read `idx_builds_status_page` or
/// `idx_builds_branch_page`. An app, pipeline, person or trigger has its own
/// index, which leaves fewer builds to read.
fn reads_page_index(params: &ListBuildsQuery) -> bool {
    (params.status.is_some() || params.branch.is_some())
        && params.project_id.is_none()
        && params.pipeline_id.is_none()
        && params.actor.is_none()
        && params.trigger.is_none()
        && crate::session::current_project_limit().is_none()
}

/// Whether the list should read `idx_builds_project_page` or
/// `idx_builds_pipeline_page`: one app's or pipeline's builds by date and
/// nothing else. Another filter may match few builds, and reading in page
/// order would then look at every build of the app to fill the page.
fn reads_app_page_index(params: &ListBuildsQuery, order_by: &str) -> bool {
    (params.project_id.is_some() || params.pipeline_id.is_some())
        && order_by.starts_with("builds.created_at ")
        && params.status.is_none()
        && params.branch.is_none()
        && params.workflow.is_none()
        && params.trigger.is_none()
        && params.actor.is_none()
        && params.commit_sha.is_none()
        && params.mine != Some(true)
        && params.q.is_none()
        && crate::session::current_project_limit().is_none()
}

/// WHERE clause naming the builds of one page when `status` lists several
/// values. SQLite cannot merge statuses in date order, so it would sort every
/// match; this takes the first `offset + limit` builds of each status and
/// sorts only those. `None` when the plain query already reads in page order.
fn merged_status_page(
    params: &ListBuildsQuery,
    where_clause: &str,
    order_by: &str,
    limit: i64,
    offset: i64,
    binds: &mut Vec<String>,
) -> Option<String> {
    let statuses = split_filter_values(params.status.as_deref()?);
    if statuses.len() < 2
        || params.branch.is_some()
        || !reads_page_index(params)
        || !order_by.starts_with("builds.created_at ")
    {
        return None;
    }
    let mut bind = |value: String| {
        binds.push(value);
        binds.len()
    };
    let reach = bind(offset.saturating_add(limit).to_string());
    let limit = bind(limit.to_string());
    let offset = bind(offset.to_string());
    let newest = statuses
        .into_iter()
        .map(|status| {
            format!(
                "SELECT * FROM (SELECT builds.id, builds.created_at FROM builds \
                 {where_clause} AND builds.status = ?{} \
                 ORDER BY {order_by} LIMIT CAST(?{reach} AS INTEGER))",
                bind(status.to_string())
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    Some(format!(
        "WHERE builds.id IN (SELECT builds.id FROM ({newest}) AS builds ORDER BY {order_by} \
         LIMIT CAST(?{limit} AS INTEGER) OFFSET CAST(?{offset} AS INTEGER))"
    ))
}

fn build_order_clause(sort: Option<&str>, direction: Option<&str>) -> Result<String, ApiFailure> {
    let column = match sort.unwrap_or("created_at") {
        "created_at" => "builds.created_at",
        "status" => "builds.status COLLATE NOCASE",
        "project_name" => "projects.name COLLATE NOCASE",
        "pipeline_name" => "pipelines.name COLLATE NOCASE",
        "branch" => "builds.branch COLLATE NOCASE",
        _ => {
            return Err(bad_request(
                "invalid_input",
                "sort must be created_at, status, project_name, pipeline_name, or branch",
            ));
        }
    };
    let direction = match direction.unwrap_or("desc") {
        "asc" => "ASC",
        "desc" => "DESC",
        _ => {
            return Err(bad_request(
                "invalid_input",
                "direction must be asc or desc",
            ));
        }
    };

    Ok(format!("{column} {direction}, builds.id {direction}"))
}

#[derive(Debug, Deserialize)]
pub struct BuildChangelogPreviewQuery {
    pub pipeline_id: String,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
}

fn escape_markdown_inline(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('*', "\\*")
        .replace('_', "\\_")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('<', "\\<")
        .replace('>', "\\>")
}

pub(crate) fn changelog_markdown(commits: Vec<crate::integrations::CommitSummary>) -> String {
    let mut markdown = String::new();
    let total = commits.len();
    for (index, commit) in commits.into_iter().enumerate() {
        let title = commit
            .title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let author = commit
            .author
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if title.is_empty() {
            continue;
        }
        let line = format!(
            "- {} — {}\n",
            escape_markdown_inline(&title),
            escape_markdown_inline(&author)
        );
        if markdown.len() + line.len() > 3_900 {
            let remaining = total.saturating_sub(index);
            markdown.push_str(&format!("- …and {remaining} more changes\n"));
            break;
        }
        markdown.push_str(&line);
    }
    markdown.trim_end().to_string()
}

/// Release notes written for a build's store uploads. Saved after the
/// insert: the runner reads them only when it reaches the publish step.
async fn save_store_notes(
    pool: &sqlx::SqlitePool,
    build_id: &str,
    notes: &str,
) -> Result<(), ApiFailure> {
    sqlx::query("UPDATE builds SET store_notes = ?1 WHERE id = ?2")
        .bind(notes)
        .bind(build_id)
        .execute(pool)
        .await
        .map_err(map_store_error("Failed to save the release notes"))?;
    Ok(())
}

/// `GET /v1/projects/{project_id}/builds/changelog-preview` — draft release notes.
pub async fn preview_build_changelog(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Query(params): Query<BuildChangelogPreviewQuery>,
) -> ApiResult<BuildChangelogPreviewResponse> {
    let pool = state.db.clone();
    crate::project_rbac::require_project_access(
        &pool,
        &auth.0,
        &project_id,
        ProjectPermission::TriggerBuild,
    )
    .await?;

    let project = sqlx::query("SELECT repository_id FROM projects WHERE id = ?1")
        .bind(&project_id)
        .fetch_optional(&pool)
        .await
        .map_err(map_store_error("Failed to fetch project"))?
        .ok_or_else(|| not_found("not_found", "Project not found"))?;
    let repository_id: Option<String> = project.get("repository_id");
    let repository_id = repository_id.ok_or_else(|| {
        conflict(
            "source_not_configured",
            "Project is not linked to a source repository",
        )
    })?;
    let pipeline_exists: bool =
        sqlx::query_scalar("SELECT COUNT(*) > 0 FROM pipelines WHERE id = ?1 AND project_id = ?2")
            .bind(&params.pipeline_id)
            .bind(&project_id)
            .fetch_one(&pool)
            .await
            .unwrap_or(false);
    if !pipeline_exists {
        return Err(not_found("not_found", "Pipeline not found in this project"));
    }

    let commit_sha = crate::util::trim_opt(params.commit_sha);
    let default_branch = crate::repository_config_files::default_branch(&pool, &project_id)
        .await
        .map_err(map_store_error("Failed to read the default branch"))?;
    let branch = crate::util::trim_opt(params.branch).or(default_branch);
    // The dialog shows the head commit's subject next to its hash, so read
    // both from the source. Drafted notes list commits oldest first and skip
    // some, so their first line is not the head commit.
    let (target_commit, target_commit_title) = match commit_sha {
        Some(commit_sha) => (commit_sha, None),
        None => {
            let head = crate::integrations::resolve_branch_head(
                &pool,
                &state.encryption_key,
                &repository_id,
                branch
                    .as_deref()
                    .ok_or_else(|| bad_request("invalid_input", "Provide branch or commit_sha"))?,
            )
            .await?;
            (head.sha, head.title)
        }
    };
    let base_commit: Option<String> = sqlx::query_scalar(
        "SELECT commit_sha FROM builds \
         WHERE project_id = ?1 AND pipeline_id = ?2 AND status = 'succeeded' \
           AND commit_sha IS NOT NULL \
         ORDER BY build_number DESC LIMIT 1",
    )
    .bind(&project_id)
    .bind(&params.pipeline_id)
    .fetch_optional(&pool)
    .await
    .map_err(map_store_error("Failed to fetch previous build revision"))?;
    let markdown = match base_commit.as_deref() {
        Some(base) if base != target_commit => changelog_markdown(
            crate::integrations::compare_commits(
                &pool,
                &state.encryption_key,
                &repository_id,
                base,
                &target_commit,
            )
            .await?,
        ),
        _ => String::new(),
    };

    Ok(Json(BuildChangelogPreviewResponse {
        base_commit,
        target_commit,
        target_commit_title,
        markdown,
    }))
}

/// Reject a build whose Google Play publish step would fail because its
/// service account secret is missing, instead of failing after the build.
async fn require_google_play_secret(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    pipeline_id: &str,
) -> Result<(), ApiFailure> {
    let store_error = |e: anyhow::Error| {
        error!(error = %e, "failed to check Google Play publishing");
        internal_err("store_error", "Failed to check Google Play publishing")
    };
    let Some((config, _)) = crate::pipeline_publish::load_google_play(pool, pipeline_id)
        .await
        .map_err(store_error)?
    else {
        return Ok(());
    };
    // A pipeline without an account builds and does not upload.
    if !config.enabled
        || config.service_account_secret.trim().is_empty()
        || crate::secrets::secret_name_visible(
            pool,
            project_id,
            Some(pipeline_id),
            &config.service_account_secret,
        )
        .await
        .map_err(store_error)?
    {
        return Ok(());
    }
    Err(conflict(
        "publish_secret_missing",
        format!(
            "This pipeline uploads to Google Play with the secret {}, which is not stored. Add \
             it to the app's credentials, then run the build again.",
            config.service_account_secret
        ),
    ))
}

/// What a build of `workflow` signs and publishes with, from the pipeline's
/// workflow settings and the file's `signing`. `Err` explains a reference
/// the project's credential library cannot satisfy. Without a file the
/// workflow is not known, and any saved gate holds.
async fn workflow_binding(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    pipeline_id: &str,
    file: Option<&RepositoryConfig>,
    workflow: Option<&str>,
    selected_platforms: Option<&[BuildPlatform]>,
) -> Result<crate::signing_identities::WorkflowBinding, crate::signing_identities::Unresolved> {
    if file.is_none() && workflow.is_none() {
        return crate::signing_identities::strictest_gates(pool, pipeline_id).await;
    }
    // A file's only workflow runs without being named; its settings, such as
    // the approval gate, hold all the same.
    let only = file.map(|config| config.workflow_names());
    let workflow = workflow.or(match only.as_deref() {
        Some([only]) => Some(*only),
        _ => None,
    });
    let plan = file.and_then(|config| {
        config
            .plan(oore_contract::PlanRequest {
                workflow,
                selected_platforms,
                ..oore_contract::PlanRequest::default()
            })
            .ok()
    });
    let (signing, app_store, play, environments, review, compliance) =
        plan.map_or_default(|plan| {
            let app_store = plan
                .publish
                .app_store
                .as_ref()
                .filter(|planned| planned.error.is_none())
                .map(|planned| &planned.spec);
            let review = app_store.and_then(crate::signing_identities::AppStoreReview::from_spec);
            let compliance = app_store.and_then(|spec| spec.uses_non_exempt_encryption);
            (
                plan.signing,
                plan.publish.needs_app_store_export(),
                plan.publish.play.is_some(),
                plan.publish.environments,
                review,
                compliance,
            )
        });
    let mut binding = crate::signing_identities::resolve_workflow_binding(
        pool,
        project_id,
        pipeline_id,
        workflow,
        &signing,
        app_store,
        &environments,
    )
    .await?;
    if !binding.publish_disabled {
        binding.app_store_review = review;
        binding.export_compliance = compliance;
        binding.play_upload = play;
    }
    Ok(binding)
}

/// `POST /v1/projects/{project_id}/builds` — create a new build (manual/API trigger).
pub async fn create_build(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Json(req): Json<CreateBuildRequest>,
) -> Result<(StatusCode, Json<CreateBuildResponse>), ApiFailure> {
    let pool = state.db.clone();

    crate::project_rbac::require_project_access(
        &pool,
        &auth.0,
        &project_id,
        ProjectPermission::TriggerBuild,
    )
    .await?;

    let requested_branch = trim_opt(req.branch);
    let mut commit_sha = trim_opt(req.commit_sha);
    if commit_sha.as_deref().is_some_and(|sha| {
        !matches!(sha.len(), 40 | 64) || !sha.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        return Err(invalid_input("commit_sha must be a full commit hash"));
    }
    let trigger_ref = trim_opt(req.trigger_ref);
    let changelog = trim_opt(req.changelog);
    if changelog
        .as_ref()
        .is_some_and(|value| value.chars().count() > 4_000)
    {
        return Err(invalid_input("Changelog must be 4,000 characters or fewer"));
    }
    let rehearsal = req.rehearsal.unwrap_or(false);
    let store_notes = trim_opt(req.store_notes);
    if store_notes
        .as_ref()
        .is_some_and(|value| value.chars().count() > 4_000)
    {
        return Err(invalid_input(
            "Release notes must be 4,000 characters or fewer",
        ));
    }

    // Verify project exists and has source linkage.
    let project_row = sqlx::query("SELECT repository_id FROM projects WHERE id = ?1")
        .bind(&project_id)
        .fetch_optional(&pool)
        .await
        .map_err(map_store_error("Failed to fetch project"))?
        .ok_or_else(|| not_found("not_found", "Project not found"))?;

    let repository_id: String = project_row
        .get::<Option<String>, _>("repository_id")
        .ok_or_else(|| {
            conflict(
                "source_not_configured",
                "Project is not linked to a source repository. Link a repository before triggering builds.",
            )
        })?;

    let default_branch = crate::repository_config_files::default_branch(&pool, &project_id)
        .await
        .map_err(map_store_error("Failed to read the default branch"))?;
    let branch =
        requested_branch.or_else(|| commit_sha.is_none().then_some(default_branch).flatten());
    if commit_sha.is_none() && branch.is_none() {
        return Err(invalid_input(
            "Provide branch or commit_sha, or set a project default_branch before triggering builds.",
        ));
    }
    let trigger_ref = trigger_ref.or_else(|| branch.clone());

    let pipeline_row = sqlx::query(
        "SELECT id, config_path, execution_config, concurrency, \
                timeout_minutes, approval_policy, workflow \
         FROM pipelines WHERE id = ?1 AND project_id = ?2",
    )
    .bind(&req.pipeline_id)
    .bind(&project_id)
    .fetch_optional(&pool)
    .await
    .map_err(map_store_error("Failed to fetch pipeline"))?
    .ok_or_else(|| not_found("not_found", "Pipeline not found in this project"))?;

    let pipeline = PipelineBuildConfig::from_row(&pipeline_row);
    let selected_platforms =
        validate_selected_platforms(req.platforms, &pipeline.execution_config.platforms)?;
    let approval_required = pipeline.approval_policy.applies_to("manual");

    if selected_platforms
        .as_deref()
        .unwrap_or(&pipeline.execution_config.platforms)
        .contains(&BuildPlatform::Android)
    {
        require_google_play_secret(&pool, &project_id, &req.pipeline_id).await?;
    }

    let code = if commit_sha.is_none() {
        OF_THE_BRANCH
    } else {
        OF_THE_COMMIT
    };
    let every_platform = selected_platforms
        .as_ref()
        .is_none_or(|selected| selected.len() == pipeline.execution_config.platforms.len());
    if let Some(commit) = commit_sha.as_deref() {
        let on = match branch.clone() {
            Some(branch) => Some(branch),
            None => crate::repository_config_files::default_branch(&pool, &project_id)
                .await
                .map_err(map_store_error("Failed to read the default branch"))?,
        };
        let Some(on) = on else {
            return Err(invalid_input(
                "Provide the branch that has commit_sha, or set a project default_branch.",
            ));
        };
        crate::integrations::require_commit_on_branch(
            &pool,
            &state.encryption_key,
            &repository_id,
            commit,
            &on,
        )
        .await?;
    } else {
        commit_sha = Some(
            crate::integrations::resolve_branch_commit(
                &pool,
                &state.encryption_key,
                &repository_id,
                branch.as_deref().expect("branch presence checked"),
            )
            .await?,
        );
    }

    // The request's workflow, else the pipeline's default.
    let workflow = match trim_opt(req.workflow) {
        Some(name) => Some(crate::pipelines::normalize_workflow_name(&name)?),
        None => pipeline.workflow,
    };
    let file = crate::pipelines::check_build_workflow(
        &state,
        &project_id,
        &pipeline.config_path,
        commit_sha.as_deref().expect("commit resolved"),
        workflow.as_deref(),
    )
    .await?;
    let binding = workflow_binding(
        &pool,
        &project_id,
        &req.pipeline_id,
        file.as_deref(),
        workflow.as_deref(),
        selected_platforms.as_deref(),
    )
    .await
    .map_err(|unresolved| bad_request("invalid_signing", unresolved.message))?;
    let approval_required = binding.approval_required.unwrap_or(approval_required);

    let now = now_unix();
    let build_id = Uuid::new_v4().to_string();

    let repo_url = resolve_repository_clone_url(&pool, &repository_id)
        .await?
        .ok_or_else(|| {
            conflict(
                "source_unresolvable",
                "Project source repository could not be resolved. Reconnect the source integration and repository mapping.",
            )
        })?;

    let mut config_snapshot = create_config_snapshot(
        &pipeline.config_path,
        &pipeline.execution_config,
        pipeline.timeout_minutes,
        "manual",
        commit_sha.as_deref(),
        branch.as_deref(),
        (&repository_id, &repo_url),
    );
    if let Some(selected_platforms) = selected_platforms {
        config_snapshot["selected_platforms"] = serde_json::json!(selected_platforms);
    }
    set_snapshot_workflow_name(&mut config_snapshot, workflow.as_deref());
    binding.write_to(&mut config_snapshot);
    settle_for_linux(&pool, &mut config_snapshot, &pipeline.execution_config)
        .await
        .map_err(map_store_error("Failed to look for runners"))?;
    if rehearsal {
        config_snapshot["rehearsal"] = serde_json::json!(true);
    } else if every_platform {
        config_snapshot[LIKE_A_PUSH] = serde_json::json!(code);
    }

    let snapshot_str = config_snapshot.to_string();
    let inserted = insert_build_with_retry(
        &pool,
        &BuildInsertBinds {
            build_id: &build_id,
            project_id: &project_id,
            pipeline_id: &req.pipeline_id,
            actor: Some(&auth.0.email),
            event_type: None,
            trigger_ref: trigger_ref.as_deref(),
            commit_sha: commit_sha.as_deref(),
            branch: branch.as_deref(),
            changelog: changelog.as_deref(),
            config_snapshot: &snapshot_str,
            webhook_id: None,
            now,
            trigger_type: "manual",
            source_build_id: None,
            cancel_previous: pipeline.concurrency.cancel_previous,
            approval_required,
            queued_reason: &with_platform_note("build created", &config_snapshot),
        },
    )
    .await?;
    if !inserted {
        return Err(conflict(
            "source_changed",
            "The project source changed while this build was being created. Review the source and trigger the build again.",
        ));
    }

    if let Some(notes) = &store_notes {
        save_store_notes(&pool, &build_id, notes).await?;
    }
    let mut build = load_build_row(&pool, &build_id).await?;
    build.runner_policy_block_reason =
        runner_policy_block_reason_for_project(&pool, &project_id).await?;

    let details = serde_json::json!({
        "project_id": project_id,
        "pipeline_id": req.pipeline_id,
        "build_number": build.build_number,
        "trigger_type": "manual",
        "created_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "build_created",
        "build",
        Some(&build_id),
        Some(&details),
    )
    .await;

    announce_queued_build(
        &pool,
        &state.encryption_key,
        &build_id,
        Some(&auth.0.user_id),
        approval_required,
    )
    .await;

    info!(
        build_id = %build_id,
        build_number = build.build_number,
        project_id = %project_id,
        "build created"
    );

    Ok((StatusCode::CREATED, Json(CreateBuildResponse { build })))
}

/// How many builds match, when the page itself shows it: it holds the last
/// one. A search reads every build, so this saves reading them all again.
fn total_from_page(rows: usize, limit: i64, offset: i64) -> Option<i64> {
    let rows = rows as i64;
    (rows < limit && (rows > 0 || offset == 0)).then(|| offset + rows)
}

/// `GET /v1/builds` — list builds with filters.
pub async fn list_builds(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<ListBuildsQuery>,
) -> ApiResult<ListBuildsResponse> {
    let pool = &state.db;

    let requested_limit = params.limit.unwrap_or(50);
    if requested_limit <= 0 {
        return Err(invalid_input("limit must be greater than zero"));
    }
    if params.offset.is_some_and(|offset| offset < 0) {
        return Err(invalid_input("offset must not be negative"));
    }
    let limit = requested_limit.min(200);
    let offset = params.offset.unwrap_or(0);
    let order_by = build_order_clause(params.sort.as_deref(), params.direction.as_deref())?;

    let viewer =
        (auth.0.role != "owner" && auth.0.role != "admin").then_some(auth.0.user_id.as_str());
    let (mut conditions, mut bind_values) = build_list_conditions(&params, viewer)?;
    if params.mine == Some(true) {
        push_mine_scope(
            &auth.0.user_id,
            &auth.0.email,
            &mut conditions,
            &mut bind_values,
        );
    }
    if reads_page_index(&params) || reads_app_page_index(&params, &order_by) {
        conditions.push(PAGE_INDEX_CONDITION.to_string());
    }

    let where_clause = where_sql(&conditions);

    let count_query = format!(
        "SELECT COUNT(*) FROM builds {}",
        where_sql(&whole_set_conditions(&conditions, &[PAGE_INDEX_CONDITION]))
    );
    let mut page_binds = bind_values.clone();
    let merged = merged_status_page(
        &params,
        &where_clause,
        &order_by,
        limit,
        offset,
        &mut page_binds,
    );
    // The merged clause already skipped to the page.
    let page_offset = if merged.is_some() { 0 } else { offset };
    let page_where = merged.as_deref().unwrap_or(&where_clause);
    let list_query = build_list_query(page_where, &order_by, page_binds.len());

    let mut list_q = sqlx::query(sqlx::AssertSqlSafe(list_query));
    for val in &page_binds {
        list_q = list_q.bind(val);
    }
    list_q = list_q.bind(limit).bind(page_offset);

    let rows = list_q
        .fetch_all(pool)
        .await
        .map_err(map_store_error("Failed to list builds"))?;

    let total = match total_from_page(rows.len(), limit, offset) {
        Some(total) => total,
        None => {
            let mut count_q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(count_query));
            for val in &bind_values {
                count_q = count_q.bind(val);
            }
            count_q.fetch_one(pool).await.unwrap_or(0)
        }
    };

    let builds = rows.iter().map(row_to_redacted_build).collect();

    Ok(Json(ListBuildsResponse { builds, total }))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListBuildActorsQuery {
    pub project_id: Option<String>,
    pub q: Option<String>,
    pub limit: Option<i64>,
}

const ACTOR_IS_KNOWN: &str = "builds.trigger_actor IS NOT NULL";

/// Distinct actors of the builds `viewer` can see, most recently active first.
async fn query_build_actors(
    pool: &sqlx::SqlitePool,
    params: &ListBuildActorsQuery,
    viewer: Option<&str>,
) -> Result<Vec<String>, ApiFailure> {
    let limit = params.limit.unwrap_or(50);
    if limit <= 0 {
        return Err(invalid_input("limit must be greater than zero"));
    }
    let limit = limit.min(200);
    let mut conditions = vec![ACTOR_IS_KNOWN.to_string()];
    let mut binds = Vec::new();
    push_viewer_scope(viewer, &mut conditions, &mut binds);
    // An API token limited to chosen apps lists only their people.
    if let Some(limit) = crate::session::current_project_limit_sql("builds.project_id") {
        conditions.push(limit);
    }
    push_eq_filter(
        "builds.project_id",
        trim_opt(params.project_id.clone()).as_deref(),
        &mut conditions,
        &mut binds,
    );
    if let Some(q) = trim_opt(params.q.clone()) {
        if q.chars().count() > 200 {
            return Err(invalid_input("q must be at most 200 characters"));
        }
        binds.push(format!("%{}%", escape_like(&q.to_lowercase())));
        conditions.push(format!(
            "lower(builds.trigger_actor) LIKE ?{} ESCAPE '\\'",
            binds.len()
        ));
    }
    let sql = format!(
        "SELECT builds.trigger_actor FROM builds WHERE {} \
         GROUP BY builds.trigger_actor \
         ORDER BY MAX(builds.created_at) DESC, builds.trigger_actor LIMIT ?{}",
        whole_set_conditions(&conditions, &[ACTOR_IS_KNOWN]).join(" AND "),
        binds.len() + 1
    );
    let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    query
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(map_store_error("Failed to list build actors"))
}

/// `GET /v1/builds/actors` — who triggered the builds the caller can see.
pub async fn list_build_actors(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<ListBuildActorsQuery>,
) -> ApiResult<ListBuildActorsResponse> {
    let viewer =
        (auth.0.role != "owner" && auth.0.role != "admin").then_some(auth.0.user_id.as_str());
    let actors = query_build_actors(&state.db, &params, viewer).await?;
    Ok(Json(ListBuildActorsResponse { actors }))
}

#[derive(Debug, Deserialize)]
pub struct GetBuildQuery {
    /// Hold the request up to this many seconds (1 to 60) until the build
    /// changes.
    pub wait: Option<u64>,
    /// With `wait`: answer at once when the build changed after this Unix
    /// time in seconds.
    pub since_updated_at: Option<i64>,
}

/// Longest a `wait` request may hold.
const MAX_BUILD_WAIT_SECS: u64 = 60;
/// Waiting requests one token (or browser session's person) may hold at once.
const MAX_BUILD_WAITS_PER_KEY: usize = 16;
/// Waiting requests one person may hold across all their tokens.
const MAX_BUILD_WAITS_PER_USER: usize = 32;

#[derive(Default)]
struct BuildWaiters {
    by_key: HashMap<String, usize>,
    by_user: HashMap<String, usize>,
}

static BUILD_WAITERS: std::sync::LazyLock<std::sync::Mutex<BuildWaiters>> =
    std::sync::LazyLock::new(Default::default);

/// One held `wait` request, counted against its token (see
/// `SessionInfo::limit_key`) and its person until dropped.
struct BuildWaitSlot {
    user_id: String,
    limit_key: String,
}

impl BuildWaitSlot {
    fn acquire(user_id: &str, limit_key: &str) -> Option<Self> {
        let mut waiters = BUILD_WAITERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if waiters.by_key.get(limit_key).copied().unwrap_or(0) >= MAX_BUILD_WAITS_PER_KEY
            || waiters.by_user.get(user_id).copied().unwrap_or(0) >= MAX_BUILD_WAITS_PER_USER
        {
            return None;
        }
        *waiters.by_key.entry(limit_key.to_string()).or_default() += 1;
        *waiters.by_user.entry(user_id.to_string()).or_default() += 1;
        Some(Self {
            user_id: user_id.to_string(),
            limit_key: limit_key.to_string(),
        })
    }
}

impl Drop for BuildWaitSlot {
    fn drop(&mut self) {
        let mut waiters = BUILD_WAITERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let BuildWaiters { by_key, by_user } = &mut *waiters;
        for (map, key) in [(by_key, &self.limit_key), (by_user, &self.user_id)] {
            if let Some(count) = map.get_mut(key) {
                *count -= 1;
                if *count == 0 {
                    map.remove(key);
                }
            }
        }
    }
}

/// Holds a `wait` request until the build changes after `since`, finishes,
/// or `wait` seconds pass. Wakes on the live event hub, which scans for
/// changes only while someone listens, so each waiter costs no queries.
async fn wait_for_build_change(
    state: &AppState,
    auth: &AuthUser,
    build_id: &str,
    wait: u64,
    since: Option<i64>,
) -> Result<(), ApiFailure> {
    if !(1..=MAX_BUILD_WAIT_SECS).contains(&wait) {
        return Err(invalid_input("wait must be between 1 and 60 seconds"));
    }
    let pool = &state.db;
    // Subscribe before reading, so a change between the read and the wait
    // still wakes it.
    let mut events = state.events.subscribe();
    let load = || async {
        sqlx::query("SELECT project_id, status, updated_at FROM builds WHERE id = ?1")
            .bind(build_id)
            .fetch_optional(pool)
            .await
            .map_err(map_store_error("Failed to fetch build"))
    };
    let Some(row) = load().await? else {
        return Ok(());
    };
    let project_id: String = row.get("project_id");
    crate::project_rbac::require_project_access(
        pool,
        &auth.0,
        &project_id,
        ProjectPermission::Read,
    )
    .await?;
    let status: String = row.get("status");
    let updated_at: i64 = row.get("updated_at");
    let since = since.unwrap_or(updated_at);
    if crate::util::is_terminal_build_status(&status) || updated_at > since {
        return Ok(());
    }
    let _slot = BuildWaitSlot::acquire(&auth.0.user_id, &auth.0.limit_key()).ok_or_else(|| {
        api_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_waits",
            "Too many requests are waiting for builds (16 per token, 32 per person); let one finish, then try again",
        )
    })?;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv()).await;
        let recheck = match event {
            Err(_) => return Ok(()),
            Ok(Ok(sequenced)) => match sequenced.event {
                crate::events::LiveEvent::Build(changed) => changed.build_id == build_id,
                crate::events::LiveEvent::Resync(_) => true,
                _ => false,
            },
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => true,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return Ok(()),
        };
        if recheck {
            let Some(row) = load().await? else {
                return Ok(());
            };
            let now_status: String = row.get("status");
            let updated_at: i64 = row.get("updated_at");
            // Times are whole seconds, so a second change in one second shows
            // only in the status.
            if now_status != status || updated_at > since {
                return Ok(());
            }
        }
    }
}

/// `GET /v1/builds/{build_id}` — build detail with events timeline.
pub async fn get_build(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(build_id): Path<String>,
    Query(params): Query<GetBuildQuery>,
) -> ApiResult<BuildDetailResponse> {
    if let Some(wait) = params.wait {
        wait_for_build_change(&state, &auth, &build_id, wait, params.since_updated_at).await?;
    }
    let pool = &state.db;

    let build_row = sqlx::query(concat!(build_detail_select!(), " WHERE builds.id = ?1"))
        .bind(&build_id)
        .fetch_optional(pool)
        .await
        .map_err(map_store_error("Failed to fetch build"))?
        .ok_or_else(|| not_found("not_found", "Build not found"))?;

    let project_id: String = build_row.get("project_id");
    let effective = crate::project_rbac::require_project_access(
        pool,
        &auth.0,
        &project_id,
        ProjectPermission::Read,
    )
    .await?;

    let mut build = row_to_redacted_build(&build_row);
    if let Some(approval) = build
        .approval
        .as_mut()
        .filter(|approval| approval.state == BuildApprovalState::Pending)
    {
        approval.can_decide = may_decide_build_approval(
            pool,
            &project_id,
            &build_id,
            &effective,
            &auth.0.user_id,
        )
        .await
        .map_or_else(
            |e| {
                warn!(build_id = %build_id, error = %e, "failed to check who may approve the build");
                Some(false)
            },
            Some,
        );
    }

    let events = fetch_build_events(pool, &build_id).await?;
    let retryable_steps = crate::step_retry::retryable_steps(pool, &build)
        .await
        .unwrap_or_else(|e| {
            warn!(build_id = %build_id, error = %e, "failed to check retryable steps");
            Vec::new()
        });

    let destinations = crate::build_send::destinations(pool, &build)
        .await
        .unwrap_or_else(|e| {
            warn!(build_id = %build_id, error = %e, "failed to check where the build can go");
            Vec::new()
        });

    let queue = crate::queue_estimate::estimate(pool, &build_id, now_unix())
        .await
        .unwrap_or_else(|e| {
            warn!(build_id = %build_id, error = %e, "failed to estimate the queue wait");
            None
        });

    let retention = build_retention(pool, &build_id).await.unwrap_or_else(|e| {
        warn!(build_id = %build_id, error = %e, "failed to work out the build's retention");
        None
    });

    let release_notes = crate::version_notes::for_build(pool, &build_id)
        .await
        .unwrap_or_else(|e| {
            warn!(build_id = %build_id, error = %e, "failed to load the release notes");
            None
        });

    let retries = crate::step_retry::retries_of(pool, &build_id)
        .await
        .unwrap_or_else(|e| {
            warn!(build_id = %build_id, error = %e, "failed to load the build's retries");
            Vec::new()
        });

    Ok(Json(BuildDetailResponse {
        build,
        events,
        retryable_steps,
        destinations,
        queue,
        retention,
        release_notes,
        retries,
    }))
}

/// Why retention keeps a finished build and when its age limit removes it.
pub(crate) async fn build_retention(
    pool: &sqlx::SqlitePool,
    build_id: &str,
) -> Result<Option<oore_contract::BuildRetention>, sqlx::Error> {
    let Some(row) = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT b.project_id, b.status, b.kept_at, \
                COALESCE(b.finished_at, b.created_at) AS finished_at, \
                EXISTS (SELECT 1 FROM releases r WHERE r.build_id = b.id AND {}) AS by_release \
         FROM builds b WHERE b.id = ?1",
        crate::background::RELEASE_KEEPS_BUILD
    )))
    .bind(build_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let status: String = row.get("status");
    if !matches!(
        status.as_str(),
        "succeeded" | "failed" | "canceled" | "timed_out"
    ) {
        return Ok(None);
    }
    let project_id: String = row.get("project_id");
    let policy = crate::retention::load_effective_policy(pool, &project_id).await?;
    let kept = row.get::<Option<i64>, _>("kept_at").is_some();
    let kept_by_release = row.flag("by_release");
    let kept_by_status = policy.keep_statuses.iter().any(|kept| kept == &status);
    let expires_at = (policy.enabled && !kept && !kept_by_release && !kept_by_status)
        .then_some(policy.max_age_days)
        .flatten()
        // A date out of range is never reached, as without a limit.
        .and_then(|days| {
            row.get::<i64, _>("finished_at")
                .checked_add(days.checked_mul(86_400)?)
        });
    Ok(Some(oore_contract::BuildRetention {
        kept,
        kept_by_release,
        kept_by_status,
        expires_at,
    }))
}

/// `POST /v1/builds/{build_id}/cancel` — cancel a build.
pub async fn cancel_build(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(build_id): Path<String>,
) -> ApiResult<CancelBuildResponse> {
    let pool = &state.db;
    let project_id = fetch_build_project_id(pool, &build_id).await?;

    crate::project_rbac::require_project_access(
        pool,
        &auth.0,
        &project_id,
        ProjectPermission::CancelBuild,
    )
    .await?;

    let from_status: Option<String> = sqlx::query_scalar("SELECT status FROM builds WHERE id = ?1")
        .bind(&build_id)
        .fetch_optional(pool)
        .await
        .map_err(map_store_error("Failed to fetch build"))?;
    let build = transition_build(
        pool,
        &build_id,
        BuildStatus::Canceled,
        Some(&auth.0.email),
        Some("canceled by user"),
    )
    .await?;

    let details = serde_json::json!({
        "canceled_by": auth.0.email,
        "from_status": from_status,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "build_canceled",
        "build",
        Some(&build_id),
        Some(&details),
    )
    .await;

    // Publish event for notification dispatch
    state
        .scheduler
        .publish_event(crate::scheduler::BuildStateEvent {
            build_id: build_id.clone(),
            to_status: "canceled".to_string(),
            timestamp: now_unix(),
        });

    info!(build_id = %build_id, canceled_by = %auth.0.email, "build canceled");

    Ok(Json(CancelBuildResponse {
        build: redact_env_values(build),
    }))
}

const MAX_APPROVAL_REASON_LENGTH: usize = 1_000;

/// `POST /v1/builds/{build_id}/approve` — let runners claim a gated build.
pub async fn approve_build(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(build_id): Path<String>,
    body: Option<Json<BuildApprovalRequest>>,
) -> ApiResult<BuildApprovalResponse> {
    decide_build_approval(&state, &auth, &build_id, body, BuildApprovalState::Approved).await
}

/// `POST /v1/builds/{build_id}/reject` — cancel a gated build.
pub async fn reject_build(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(build_id): Path<String>,
    body: Option<Json<BuildApprovalRequest>>,
) -> ApiResult<BuildApprovalResponse> {
    decide_build_approval(&state, &auth, &build_id, body, BuildApprovalState::Rejected).await
}

/// Record a maintainer's decision on a build waiting for approval. Approval
/// leaves the build queued for runners; rejection cancels it. Returns the new
/// build status and the timeline reason.
pub(crate) async fn record_build_approval(
    pool: &sqlx::SqlitePool,
    build_id: &str,
    actor: &str,
    decision: BuildApprovalState,
    reason: Option<&str>,
    now: i64,
) -> Result<(&'static str, String), ApiFailure> {
    let (to_status, event_reason) = match decision {
        BuildApprovalState::Approved => ("queued", "approved"),
        BuildApprovalState::Rejected => ("canceled", "rejected"),
        BuildApprovalState::Pending => {
            return Err(invalid_input("Pending is not an approval decision"));
        }
    };
    let event_reason = match reason {
        Some(reason) => format!("{event_reason} by {actor}: {reason}"),
        None => format!("{event_reason} by {actor}"),
    };

    let mut tx = pool
        .begin()
        .await
        .map_err(map_store_error("Failed to record approval"))?;
    let updated = sqlx::query(
        "UPDATE builds SET status = ?1, approval_state = ?2, approval_decided_by = ?3, \
                approval_decided_at = ?4, approval_reason = ?5, updated_at = ?4, \
                finished_at = CASE WHEN ?1 = 'canceled' THEN ?4 ELSE finished_at END \
         WHERE id = ?6 AND status = 'queued' AND approval_state = 'pending'",
    )
    .bind(to_status)
    .bind(decision.to_string())
    .bind(actor)
    .bind(now)
    .bind(reason)
    .bind(build_id)
    .execute(&mut *tx)
    .await
    .map_err(map_store_error("Failed to record approval"))?;
    if updated.rows_affected() == 0 {
        return Err(conflict(
            "not_awaiting_approval",
            "This build is not waiting for approval",
        ));
    }
    record_build_event(
        &mut *tx,
        build_id,
        Some("queued"),
        to_status,
        Some(actor),
        Some(&event_reason),
        now,
    )
    .await
    .map_err(map_store_error("Failed to record approval"))?;
    tx.commit()
        .await
        .map_err(map_store_error("Failed to record approval"))?;
    crate::runners::wake_held_claims();
    Ok((to_status, event_reason))
}

async fn check_env_approver_allowed(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    role: &EffectiveProjectRole,
    user_id: &str,
    environment_ids: &[String],
) -> anyhow::Result<bool> {
    match crate::environments::check_build_approver(
        pool,
        project_id,
        role,
        Some(user_id),
        environment_ids,
    )
    .await
    {
        Ok(()) => Ok(true),
        Err(crate::environments::EnvironmentError::Forbidden(_)) => Ok(false),
        Err(other) => Err(anyhow::anyhow!(
            "failed to check the track's approvers: {other:?}"
        )),
    }
}

/// Whether this caller may approve or reject the build, by the same rules
/// as `decide_build_approval`: a build that publishes to an environment with
/// an approval rule is decided by that environment's approvers.
pub(crate) async fn may_decide_build_approval(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    build_id: &str,
    role: &EffectiveProjectRole,
    user_id: &str,
) -> anyhow::Result<bool> {
    let environments = crate::signing_identities::job_approval_environments(pool, build_id).await?;
    if environments.is_empty() {
        return Ok(check_project_permission(
            role,
            ProjectPermission::ApproveBuild,
        ));
    }
    check_env_approver_allowed(pool, project_id, role, user_id, &environments).await
}

/// Whether a person, by their own role, may decide a build that publishes to
/// these environments. Picks who sees and hears about a track's approvals.
pub(crate) async fn person_may_approve_for_environments(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    user_id: &str,
    instance_role: &str,
    environment_ids: &[String],
) -> anyhow::Result<bool> {
    let role =
        crate::project_rbac::person_project_role(pool, user_id, instance_role, project_id).await?;
    check_env_approver_allowed(pool, project_id, &role, user_id, environment_ids).await
}

async fn decide_build_approval(
    state: &AppState,
    auth: &AuthUser,
    build_id: &str,
    body: Option<Json<BuildApprovalRequest>>,
    decision: BuildApprovalState,
) -> ApiResult<BuildApprovalResponse> {
    let pool = &state.db;
    let reason = trim_opt(body.and_then(|Json(body)| body.reason));
    if reason
        .as_ref()
        .is_some_and(|reason| reason.chars().count() > MAX_APPROVAL_REASON_LENGTH)
    {
        return Err(invalid_input(&format!(
            "Reason must be {MAX_APPROVAL_REASON_LENGTH} characters or fewer"
        )));
    }

    let project_id = fetch_build_project_id(pool, build_id).await?;
    let effective = resolve_effective_project_role(
        pool,
        &auth.0.user_id,
        &auth.0.role,
        &project_id,
        &auth.0.auth_source,
    )
    .await?;
    // A build that publishes to an environment with an approval rule is
    // decided by that environment's approvers, as a promotion would be.
    let environments = crate::signing_identities::job_approval_environments(pool, build_id)
        .await
        .map_err(map_store_error("Failed to fetch build"))?;
    if environments.is_empty() {
        require_project_permission(&effective, ProjectPermission::ApproveBuild)?;
    } else {
        crate::environments::check_build_approver(
            pool,
            &project_id,
            &effective,
            Some(&auth.0.user_id),
            &environments,
        )
        .await
        .map_err(|error| match error {
            crate::environments::EnvironmentError::Forbidden(message) => {
                forbidden("forbidden", message)
            }
            other => {
                error!(error = ?other, "failed to check the environment's approvers");
                internal_err("store_error", "Failed to check who may approve this build")
            }
        })?;
    }

    let now = now_unix();
    let (to_status, _) = record_build_approval(
        pool,
        build_id,
        &auth.0.email,
        decision,
        reason.as_deref(),
        now,
    )
    .await?;
    let audit_action = match decision {
        BuildApprovalState::Rejected => "build_rejected",
        _ => "build_approved",
    };

    let details = serde_json::json!({
        "project_id": project_id,
        "decided_by": auth.0.email,
        "reason": reason,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        audit_action,
        "build",
        Some(build_id),
        Some(&details),
    )
    .await;

    state
        .scheduler
        .publish_event(crate::scheduler::BuildStateEvent {
            build_id: build_id.to_string(),
            to_status: to_status.to_string(),
            timestamp: now,
        });

    info!(build_id, decided_by = %auth.0.email, decision = %decision, "build approval decided");

    Ok(Json(BuildApprovalResponse {
        build: load_build_row(pool, build_id).await?,
    }))
}

/// `POST /v1/builds/{build_id}/rerun` — re-run a build with the same parameters.
pub async fn rerun_build(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(build_id): Path<String>,
) -> Result<(StatusCode, Json<RerunBuildResponse>), ApiFailure> {
    let build = queue_rerun(&state, &auth, build_id, None, None).await?;
    Ok((StatusCode::CREATED, Json(RerunBuildResponse { build })))
}

/// Who asked for a build to run again.
pub(crate) enum RerunBy<'a> {
    Person(&'a AuthUser),
    /// Someone pressed "Re-run" on Oore's check on GitHub. Anyone who may
    /// write to the repository can, with no account in Oore, so this build
    /// publishes nothing: it only says again whether the commit builds.
    CommitCheck {
        /// The GitHub login that pressed it.
        actor: Option<&'a str>,
        /// The delivery, which starts a build at most once.
        webhook_id: &'a str,
    },
}

/// Queue a new build from a finished one. With `retry_steps`, the new build
/// only runs those steps against the source build's stored artifacts.
pub(crate) async fn queue_rerun(
    state: &AppState,
    auth: &AuthUser,
    build_id: String,
    retry_steps: Option<Vec<String>>,
    send: Option<&crate::build_send::Sending>,
) -> Result<Build, ApiFailure> {
    queue_rerun_by(
        &state.db,
        &state.encryption_key,
        RerunBy::Person(auth),
        build_id,
        retry_steps,
        send,
    )
    .await
}

pub(crate) async fn queue_rerun_by(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    by: RerunBy<'_>,
    build_id: String,
    retry_steps: Option<Vec<String>>,
    send: Option<&crate::build_send::Sending>,
) -> Result<Build, ApiFailure> {
    let (actor, actor_user_id, webhook_id) = match &by {
        RerunBy::Person(auth) => (
            Some(auth.0.email.as_str()),
            Some(auth.0.user_id.as_str()),
            None,
        ),
        RerunBy::CommitCheck { actor, webhook_id } => (*actor, None, Some(*webhook_id)),
    };

    let source_row = sqlx::query(
        "SELECT id, project_id, pipeline_id, build_number, status, \
         trigger_ref, commit_sha, branch, changelog, store_notes, config_snapshot, \
         approval_requested_at, step_results \
         FROM builds WHERE id = ?1",
    )
    .bind(&build_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to fetch build"))?
    .ok_or_else(|| not_found("not_found", "Build not found"))?;

    let project_id: String = source_row.get("project_id");
    let pipeline_id: String = source_row.get("pipeline_id");
    let source_build_number: i64 = source_row.get("build_number");

    // Before anything about the build is answered, its state included.
    if let RerunBy::Person(auth) = &by {
        crate::project_rbac::require_project_access(
            pool,
            &auth.0,
            &project_id,
            ProjectPermission::TriggerBuild,
        )
        .await
        .map_err(crate::project_rbac::hide_build)?;
    }

    let source_status: String = source_row.get("status");
    if !crate::util::is_terminal_build_status(&source_status) {
        return Err(conflict(
            "build_not_terminal",
            "Cannot re-run a build that is still in progress",
        ));
    }

    // A rerun must remain bound to the exact source an Owner/Admin currently
    // trusts for this project. Legacy snapshots can be upgraded only when
    // their immutable clone URL still matches that source.
    let current_repository_id: String =
        sqlx::query_scalar::<_, Option<String>>("SELECT repository_id FROM projects WHERE id = ?1")
            .bind(&project_id)
            .fetch_optional(pool)
            .await
            .map_err(map_store_error("Failed to resolve project source"))?
            .ok_or_else(|| not_found("not_found", "Project no longer exists"))?
            .ok_or_else(|| {
            conflict(
                "source_changed",
                "This build's source is no longer linked to the project. Choose the intended source, then trigger a new build.",
            )
        })?;
    let current_repo_url = resolve_repository_clone_url(pool, &current_repository_id)
        .await?
        .ok_or_else(|| {
            conflict(
                "source_changed",
                "This build's source can no longer be resolved. Repair the project source, then trigger a new build.",
            )
        })?;

    // Clone parameters from source build.
    let raw_config_snapshot: String = source_row.get("config_snapshot");
    let mut config_snapshot: serde_json::Value = serde_json::from_str(&raw_config_snapshot)
        .map_err(|_| {
            conflict(
                "source_changed",
                "This build predates reliable source tracking. Trigger a new build from the project's current source.",
            )
        })?;
    let snapshot_repository_id = config_snapshot
        .get("repository_id")
        .and_then(serde_json::Value::as_str);
    match snapshot_repository_id {
        Some(repository_id) if repository_id == current_repository_id => {}
        Some(_) => {
            return Err(conflict(
                "source_changed",
                "The project source changed after this build was created. Trigger a new build from the current source.",
            ));
        }
        None => {
            let legacy_repo_url = config_snapshot
                .get("repo_url")
                .and_then(serde_json::Value::as_str)
                .map(str::trim);
            if legacy_repo_url != Some(current_repo_url.as_str()) {
                return Err(conflict(
                    "source_changed",
                    "The project source changed after this build was created. Trigger a new build from the current source.",
                ));
            }
            let Some(snapshot) = config_snapshot.as_object_mut() else {
                return Err(conflict(
                    "source_changed",
                    "This build predates reliable source tracking. Trigger a new build from the project's current source.",
                ));
            };
            snapshot.insert(
                "repository_id".to_string(),
                serde_json::Value::String(current_repository_id),
            );
        }
    }
    // Says who was registered when the source build was queued, not this one.
    let anyone = registered_hosts(pool)
        .await
        .map_err(map_store_error("Failed to look up the runners"))?
        != (0, 0);
    if let Some(snapshot) = config_snapshot.as_object_mut() {
        snapshot.remove(ANY_RUNNER);
        if !anyone {
            snapshot.insert(ANY_RUNNER.to_string(), true.into());
        }
    }
    if let Some(send) = send {
        send.write_to(&mut config_snapshot);
    }
    if matches!(by, RerunBy::CommitCheck { .. }) {
        crate::build_send::publish_nothing(&mut config_snapshot);
    }
    // A rerun follows the pipeline's current timeout and approval policy. A
    // build that was gated stays gated, whatever event started it.
    let pipeline_row =
        sqlx::query("SELECT timeout_minutes, approval_policy FROM pipelines WHERE id = ?1")
            .bind(&pipeline_id)
            .fetch_optional(pool)
            .await
            .map_err(map_store_error("Failed to fetch pipeline"))?
            .ok_or_else(|| not_found("not_found", "Pipeline no longer exists"))?;
    let (timeout_minutes, approval_policy) = pipeline_gates(&pipeline_row);
    // `approval_requested_at` outlives the approval state, which is cleared
    // when a pending build ends without a decision.
    // The gate may have come from the workflow rather than the pipeline, so
    // the pipeline's policy alone cannot lift it. An environment's approval
    // rule follows the build into its rerun.
    let source_gated = source_row
        .get::<Option<i64>, _>("approval_requested_at")
        .is_some();
    let approval_required = approval_policy.applies_to("manual")
        || config_snapshot
            .get("environment_approval")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        || source_gated;
    if let Some(snapshot) = config_snapshot.as_object_mut() {
        snapshot.insert(
            "timeout_secs".to_string(),
            serde_json::json!(i64::from(timeout_minutes) * 60),
        );
        let step_results: Option<String> = source_row.get("step_results");
        crate::step_retry::set_retry_snapshot(
            snapshot,
            retry_steps.as_deref(),
            step_results.as_deref().filter(|_| send.is_none()),
        );
        if retry_steps.is_none() {
            snapshot.remove(crate::build_send::SNAPSHOT_KEY);
        }
    }
    let event_type = if retry_steps.is_some() {
        "retry"
    } else {
        "rerun"
    };

    let config_snapshot_str = config_snapshot.to_string();
    let branch: Option<String> = source_row.get("branch");
    let commit_sha: Option<String> = source_row.get("commit_sha");
    let trigger_ref: Option<String> = source_row.get("trigger_ref");
    let changelog: Option<String> = source_row.get("changelog");
    let store_notes: Option<String> = source_row.get("store_notes");

    let now = now_unix();
    let new_build_id = Uuid::new_v4().to_string();

    let base_reason = match &retry_steps {
        Some(_) if let Some(send) = send => {
            format!("{} from build #{source_build_number}", send.says())
        }
        Some(steps) => format!(
            "retry of {} from build #{}",
            steps.join(", "),
            source_build_number
        ),
        None if webhook_id.is_some() => format!(
            "re-run of build #{source_build_number} from its check on GitHub, publishing nothing"
        ),
        None => format!("re-run of build #{}", source_build_number),
    };
    // Insert new build (skip concurrency policy — explicit user action)
    let inserted = insert_build_with_retry(
        pool,
        &BuildInsertBinds {
            build_id: &new_build_id,
            project_id: &project_id,
            pipeline_id: &pipeline_id,
            actor,
            event_type: Some(event_type),
            trigger_ref: trigger_ref.as_deref(),
            commit_sha: commit_sha.as_deref(),
            branch: branch.as_deref(),
            changelog: changelog.as_deref(),
            config_snapshot: &config_snapshot_str,
            webhook_id,
            now,
            trigger_type: if webhook_id.is_some() {
                "webhook"
            } else {
                "manual"
            },
            source_build_id: Some(&build_id),
            cancel_previous: false,
            approval_required,
            queued_reason: &base_reason,
        },
    )
    .await?;
    if !inserted {
        // Another retry of the same upload may have been created meanwhile.
        if let Some(steps) = &retry_steps
            && let Ok(Some((_, build_number))) =
                crate::step_retry::active_retry(pool, &build_id, steps).await
        {
            return Err(crate::step_retry::retry_in_progress(
                steps.join(", ").as_str(),
                build_number,
            ));
        }
        return Err(conflict(
            "source_changed",
            "The project source changed while this rerun was being created. Trigger a new build from the current source.",
        ));
    }

    if let Some(notes) = &store_notes {
        save_store_notes(pool, &new_build_id, notes).await?;
    }
    let mut build = load_build_row(pool, &new_build_id).await?;
    build.runner_policy_block_reason =
        runner_policy_block_reason_for_project(pool, &project_id).await?;

    announce_queued_build(
        pool,
        encryption_key,
        &new_build_id,
        actor_user_id,
        approval_required,
    )
    .await;

    let details = serde_json::json!({
        "project_id": project_id,
        "pipeline_id": pipeline_id,
        "build_number": build.build_number,
        "trigger_type": if webhook_id.is_some() { "webhook" } else { "manual" },
        "source_build_id": build_id,
        "retry_steps": retry_steps,
        "created_by": actor,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        actor_user_id,
        if retry_steps.is_some() {
            "build_step_retry"
        } else {
            "build_rerun"
        },
        "build",
        Some(&new_build_id),
        Some(&details),
    )
    .await;

    info!(
        build_id = %new_build_id,
        build_number = build.build_number,
        source_build_id = %build_id,
        project_id = %project_id,
        "build re-run created"
    );

    Ok(build)
}

/// What changed in a webhook revision, for path filters.
pub enum ChangeSet<'a> {
    /// The provider did not say; path filters let the build through.
    Unknown,
    /// Files listed in the push payload.
    Files(&'a [String]),
    /// Ask the provider for the files changed from `base` to `head`.
    Compare { base: &'a str, head: &'a str },
}

/// A normalized webhook revision that may start builds.
pub struct WebhookBuildTrigger<'a> {
    pub webhook_id: &'a str,
    pub integration_id: &'a str,
    pub repo_full_name: &'a str,
    /// Provider event name, e.g. `push` or `Merge Request Hook`.
    pub event_type: &'a str,
    pub branch: Option<&'a str>,
    /// Set for tag pushes, which match `trigger_config.tags`.
    pub tag: Option<&'a str>,
    /// The branch a pull or merge request targets, which `.oore.yaml`
    /// `on.pull_request.branches` matches.
    pub target_branch: Option<&'a str>,
    pub commit_sha: &'a str,
    pub actor: Option<&'a str>,
    pub changes: ChangeSet<'a>,
}

/// A pipeline's repository file at a webhook revision, for its `on`. A
/// missing or invalid file leaves the pipeline's trigger settings in charge,
/// as before `on` was applied; an invalid file then fails the build with its
/// error. `Err` carries why the provider could not be read.
async fn pipeline_file_at(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    project_id: &str,
    config_path: &str,
    commit_sha: &str,
) -> Result<Option<RepositoryConfig>, String> {
    use crate::repository_workflows::{PipelineFile, commit_is_served, load_pipeline_file};
    let read = async || {
        load_pipeline_file(
            pool,
            encryption_key,
            project_id,
            config_path,
            Some(commit_sha),
        )
        .await
    };
    let mut file = read().await;
    if !matches!(
        file,
        Err(_)
            | Ok(Some(
                PipelineFile::Parsed { .. } | PipelineFile::Invalid { .. }
            ))
    ) {
        match commit_is_served(pool, encryption_key, project_id, config_path, commit_sha).await {
            // Once more, as the commit may have arrived since the first look.
            Ok(true) => file = read().await,
            Ok(false) => return Err(format!("the source does not serve commit {commit_sha}")),
            Err((status, body)) => return Err(format!("{status}: {}", body.0.error)),
        }
    }
    match file {
        Ok(Some(PipelineFile::Parsed { config, .. })) => Ok(Some(*config)),
        Ok(Some(PipelineFile::Invalid { path, error })) => {
            info!(
                project_id,
                path = %path,
                error = %error,
                "pipeline file is invalid; its trigger settings apply"
            );
            Ok(None)
        }
        Ok(_) => Ok(None),
        // Too large, or not text: a retry would read the same. The build says
        // what is wrong with the file.
        Err(error) if crate::repository_workflows::file_is_unreadable(&error) => Ok(None),
        Err((status, body)) => Err(format!("{status}: {}", body.0.error)),
    }
}

/// The snapshot key of a build started by hand that does what a push does:
/// every platform, and no rehearsal. It says which code the build has.
const LIKE_A_PUSH: &str = "like_a_push";
/// The branch as it was when the build was started.
const OF_THE_BRANCH: &str = "branch";
/// The commit the build was asked for.
const OF_THE_COMMIT: &str = "commit";

/// Whether the pipeline built `branch` for a delivery that came after
/// `webhook_id`, or on a schedule or by hand since. Building the older commit
/// now would put it after the newer one, cancel that build and publish over
/// it. A build of another commit, or of a part, does not count: the push
/// would be lost.
async fn built_since(
    pool: &sqlx::SqlitePool,
    webhook_id: &str,
    pipeline_id: &str,
    workflow: Option<&str>,
    event_type: &str,
    branch: Option<&str>,
    commit_sha: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM integration_webhooks late \
             JOIN builds b ON b.pipeline_id = ?2 AND b.branch = ?5 \
              AND json_extract(b.config_snapshot, '$.workflow') IS ?3 \
             LEFT JOIN integration_webhooks newer ON newer.id = b.webhook_id \
             WHERE late.id = ?1 AND CASE b.trigger_type \
                 WHEN 'webhook' THEN b.trigger_event = ?4 \
                      AND (newer.received_at, newer.rowid) > (late.received_at, late.rowid) \
                 WHEN 'schedule' THEN b.status != 'canceled' AND b.created_at >= late.received_at \
                 WHEN 'manual' THEN b.source_build_id IS NULL AND b.status != 'canceled' \
                      AND b.created_at >= late.received_at \
                      AND CASE json_extract(b.config_snapshot, '$.like_a_push') \
                          WHEN 'branch' THEN 1 \
                          WHEN 'commit' THEN lower(b.commit_sha) = lower(?6) \
                          ELSE 0 END \
                 ELSE 0 END)",
    )
    .bind(webhook_id)
    .bind(pipeline_id)
    .bind(workflow)
    .bind(event_type)
    .bind(branch)
    .bind(commit_sha)
    .fetch_one(pool)
    .await
}

/// Trigger builds from a webhook event.
pub async fn trigger_build_from_webhook(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    trigger: &WebhookBuildTrigger<'_>,
) -> Result<Vec<Build>, ApiFailure> {
    let WebhookBuildTrigger {
        webhook_id,
        integration_id,
        repo_full_name,
        branch,
        tag,
        target_branch,
        commit_sha,
        actor,
        ..
    } = *trigger;
    // Tag pushes arrive as `push` on GitHub; store and filter them as tag_push.
    let event_type = if tag.is_some() {
        "tag_push"
    } else {
        trigger.event_type
    };
    let canonical_event = TriggerConfig::normalize_event(event_type);
    let trigger_ref = tag.or(branch);

    let project_rows = sqlx::query(
        "SELECT p.id, p.repository_id, \
                CASE WHEN source.provider = 'local_git' THEN r.html_url \
                     ELSE source.host_url || '/' || r.full_name || '.git' END AS repo_url, \
                COALESCE(pref.direct_macos_runner_paused, 0) AS direct_macos_runner_paused \
         FROM projects p \
         JOIN integration_repositories r ON r.id = p.repository_id \
         JOIN integration_installations i ON i.id = r.installation_id \
         JOIN integrations source ON source.id = i.integration_id \
         LEFT JOIN instance_preferences pref ON pref.id = 1 \
         WHERE i.integration_id = ?1 AND r.full_name = ?2",
    )
    .bind(integration_id)
    .bind(repo_full_name)
    .fetch_all(pool)
    .await
    .map_err(map_store_error("Failed to resolve project"))?;

    if project_rows.is_empty() {
        info!(repo = %repo_full_name, "no projects linked to this repository");
        return Ok(Vec::new());
    }

    let mut created_builds = Vec::new();
    let now = now_unix();
    // Fetched at most once, and only when a pipeline filters on paths.
    let mut compared_files: Option<Option<Vec<String>>> = None;
    // Pipeline files at this revision, read once per project and path.
    let mut pipeline_files: HashMap<(String, String), Result<Option<RepositoryConfig>, String>> =
        HashMap::new();
    // The first pipeline that could not be matched for want of its file;
    // returned after every other pipeline had its chance to build.
    let mut deferred: Option<ApiFailure> = None;
    // Kept waiting for its source for so long that newer deliveries went ahead.
    let late = tag.is_none()
        && sqlx::query_scalar::<_, i64>(
            "SELECT received_at FROM integration_webhooks WHERE id = ?1",
        )
        .bind(webhook_id)
        .fetch_optional(pool)
        .await
        .map_err(map_store_error("Failed to load the webhook"))?
        .is_some_and(|received| {
            now - received > crate::integrations::webhooks::WEBHOOK_ORDER_HOLD_SECS
        });
    let file_event = match (canonical_event.as_str(), tag, branch) {
        (_, Some(tag), _) => Some(TriggerEvent::Tag { tag }),
        ("push", None, Some(branch)) => Some(TriggerEvent::Push { branch }),
        ("pull_request", None, _) => Some(TriggerEvent::PullRequest { target_branch }),
        _ => None,
    };

    for project_row in &project_rows {
        let project_id: String = project_row.get("id");
        let repository_id: String = project_row.get("repository_id");
        let runner_policy_block_reason = project_row
            .flag("direct_macos_runner_paused")
            .then_some(RunnerPolicyBlockReason::InstancePaused);
        let Some(repo_url) = trim_opt(project_row.get::<Option<String>, _>("repo_url")) else {
            warn!(
                project_id = %project_id,
                repo_full_name = %repo_full_name,
                "skipping webhook-triggered builds because repository URL could not be resolved"
            );
            continue;
        };

        // ponytail: one pipeline query per linked project; batch when repositories commonly map to many projects.
        let pipeline_rows = sqlx::query(
            "SELECT id, config_path, execution_config, trigger_config, concurrency, \
                    timeout_minutes, approval_policy, workflow \
             FROM pipelines WHERE project_id = ?1 AND enabled = 1",
        )
        .bind(&project_id)
        .fetch_all(pool)
        .await
        .map_err(map_store_error("Failed to fetch pipelines"))?;

        for pipeline_row in &pipeline_rows {
            let pipeline_id: String = pipeline_row.get("id");
            let pipeline = PipelineBuildConfig::from_row(pipeline_row);
            let trigger_config: TriggerConfig =
                serde_json::from_str(&pipeline_row.get::<String, _>("trigger_config"))
                    .unwrap_or_else(|e| {
                        warn!(error = %e, pipeline_id = %pipeline_id, "invalid trigger_config JSON, using default");
                        TriggerConfig::default()
                    });

            // A v2 file's `on` replaces the trigger settings.
            if file_event.is_none() && pipeline.workflow.is_some() {
                debug!(
                    pipeline_id = %pipeline_id,
                    event_type = %event_type,
                    "event is not a push, pull request or tag; skipping a pipeline with a workflow"
                );
                continue;
            }
            // Each (workflow, `on`) this event may start. A pipeline without a
            // default workflow fans out to every workflow in its file.
            let candidates: Vec<(Option<String>, Option<TriggerSpec>)> = match file_event {
                Some(_) => {
                    let key = (project_id.clone(), pipeline.config_path.trim().to_string());
                    if !pipeline_files.contains_key(&key) {
                        let config = pipeline_file_at(
                            pool,
                            encryption_key,
                            &project_id,
                            &pipeline.config_path,
                            commit_sha,
                        )
                        .await;
                        pipeline_files.insert(key.clone(), config);
                    }
                    match &pipeline_files[&key] {
                        Ok(Some(config)) => match &pipeline.workflow {
                            Some(name) => {
                                vec![(Some(name.clone()), config.triggers(Some(name)).cloned())]
                            }
                            None if config.workflow_names().len() > 1 => config
                                .workflow_names()
                                .into_iter()
                                .map(|name| {
                                    (Some(name.to_string()), config.triggers(Some(name)).cloned())
                                })
                                .collect(),
                            None => vec![(None, config.triggers(None).cloned())],
                        },
                        Ok(None) => vec![(pipeline.workflow.clone(), None)],
                        // The file's `on` may be far narrower than the trigger
                        // settings, which by default build every push. Skip
                        // the pipeline and fail the delivery once every other
                        // pipeline has had its chance, so the retry builds it
                        // without guessing.
                        Err(error) => {
                            warn!(
                                pipeline_id = %pipeline_id,
                                error = %error,
                                "could not read the pipeline file; the delivery will be retried"
                            );
                            deferred.get_or_insert_with(|| {
                                bad_gateway(
                                    "source_unavailable",
                                    format!(
                                        "Could not read the pipeline file to match its triggers: {error}"
                                    ),
                                )
                            });
                            continue;
                        }
                    }
                }
                None => vec![(pipeline.workflow.clone(), None)],
            };

            for (workflow, file_on) in candidates {
                let ref_matches = match &file_on {
                    Some(on) => file_event.is_some_and(|event| on.matches_ref(event)),
                    None => trigger_config.should_trigger(event_type, branch, tag),
                };
                if !ref_matches {
                    info!(
                        pipeline_id = %pipeline_id,
                        event_type = %event_type,
                        branch = ?branch,
                        tag = ?tag,
                        from_file = file_on.is_some(),
                        "webhook event filtered by the pipeline triggers, skipping pipeline"
                    );
                    continue;
                }
                let has_path_filters = match &file_on {
                    Some(on) => on.has_path_filters(),
                    None => trigger_config.has_path_filters(),
                };
                if tag.is_none() && has_path_filters {
                    let changed_files = match &trigger.changes {
                        ChangeSet::Unknown => None,
                        ChangeSet::Files(files) => Some(*files),
                        ChangeSet::Compare { base, head } => {
                            if compared_files.is_none() {
                                compared_files = Some(
                                    crate::integrations::changed_files(
                                        pool,
                                        encryption_key,
                                        &repository_id,
                                        base,
                                        head,
                                    )
                                    .await,
                                );
                            }
                            compared_files.as_ref().and_then(Option::as_deref)
                        }
                    };
                    let paths_match = match &file_on {
                        Some(on) => on.paths_match(changed_files),
                        None => trigger_config.paths_match(changed_files),
                    };
                    if !paths_match {
                        info!(
                            pipeline_id = %pipeline_id,
                            event_type = %event_type,
                            "no changed file matches the pipeline path filters, skipping pipeline"
                        );
                        continue;
                    }
                }

                if late
                    && built_since(
                        pool,
                        webhook_id,
                        &pipeline_id,
                        workflow.as_deref(),
                        event_type,
                        branch,
                        commit_sha,
                    )
                    .await
                    .map_err(map_store_error("Failed to look up newer builds"))?
                {
                    info!(
                        pipeline_id = %pipeline_id,
                        webhook_id,
                        "the branch was built since this delivery arrived, skipping pipeline"
                    );
                    continue;
                }

                let build_id = Uuid::new_v4().to_string();
                let key = (project_id.clone(), pipeline.config_path.trim().to_string());
                let file = pipeline_files
                    .get(&key)
                    .and_then(|config| config.as_ref().ok())
                    .and_then(Option::as_ref);
                let (config_snapshot, approval_required) = snapshot_for_unattended_build(
                    pool,
                    &project_id,
                    &pipeline_id,
                    &pipeline,
                    file,
                    workflow.as_deref(),
                    "webhook",
                    &canonical_event,
                    Some(commit_sha),
                    branch,
                    (&repository_id, &repo_url),
                )
                .await;

                let snapshot_str = config_snapshot.to_string();
                let inserted = insert_build_with_retry(
                    pool,
                    &BuildInsertBinds {
                        build_id: &build_id,
                        project_id: &project_id,
                        pipeline_id: &pipeline_id,
                        actor,
                        event_type: Some(event_type),
                        trigger_ref,
                        commit_sha: Some(commit_sha),
                        branch,
                        changelog: None,
                        config_snapshot: &snapshot_str,
                        webhook_id: Some(webhook_id),
                        now,
                        trigger_type: "webhook",
                        source_build_id: None,
                        // What runs now may be newer than a late push.
                        cancel_previous: pipeline.concurrency.cancel_previous && !late,
                        approval_required,
                        queued_reason: &with_platform_note(
                            &format!("webhook: {event_type}"),
                            &config_snapshot,
                        ),
                    },
                )
                .await?;
                if !inserted {
                    warn!(
                        project_id = %project_id,
                        pipeline_id = %pipeline_id,
                        "skipping webhook build because it already exists or the project source changed"
                    );
                    continue;
                }

                let mut build = load_build_row(pool, &build_id).await?;
                build.runner_policy_block_reason = runner_policy_block_reason;
                announce_queued_build(pool, encryption_key, &build_id, None, approval_required)
                    .await;

                info!(
                    build_id = %build_id,
                    build_number = build.build_number,
                    project_id = %project_id,
                    pipeline_id = %pipeline_id,
                    approval_required,
                    "webhook-triggered build created"
                );
                created_builds.push(build);
            }
        }
    }

    if let Some(error) = deferred {
        return Err(error);
    }
    Ok(created_builds)
}

/// Start a build for a due cron schedule. Returns the new build's ID.
pub async fn create_scheduled_build(
    pool: &sqlx::SqlitePool,
    encryption_key: &[u8],
    pipeline_id: &str,
    schedule: &ScheduleTrigger,
) -> Result<String, ApiFailure> {
    let row = sqlx::query(
        "SELECT pl.project_id, pl.config_path, pl.execution_config, \
                pl.concurrency, pl.timeout_minutes, pl.approval_policy, pl.workflow, \
                p.repository_id \
         FROM pipelines pl JOIN projects p ON p.id = pl.project_id \
         WHERE pl.id = ?1 AND pl.enabled = 1",
    )
    .bind(pipeline_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to fetch pipeline"))?
    .ok_or_else(|| not_found("not_found", "Pipeline not found or disabled"))?;

    let project_id: String = row.get("project_id");
    let repository_id: String = row
        .get::<Option<String>, _>("repository_id")
        .ok_or_else(|| {
            conflict(
                "source_not_configured",
                "Project is not linked to a source repository",
            )
        })?;
    let default_branch = crate::repository_config_files::default_branch(pool, &project_id)
        .await
        .map_err(map_store_error("Failed to read the default branch"))?;
    let branch = trim_opt(schedule.branch.clone())
        .or(default_branch)
        .ok_or_else(|| {
            conflict(
                "invalid_input",
                "The schedule has no branch and the project has no default branch",
            )
        })?;
    let repo_url = resolve_repository_clone_url(pool, &repository_id)
        .await?
        .ok_or_else(|| {
            conflict(
                "source_unresolvable",
                "Project source repository could not be resolved",
            )
        })?;
    let commit_sha =
        crate::integrations::resolve_branch_commit(pool, encryption_key, &repository_id, &branch)
            .await?;

    let pipeline = PipelineBuildConfig::from_row(&row);
    let file = match crate::repository_workflows::load_pipeline_file(
        pool,
        encryption_key,
        &project_id,
        &pipeline.config_path,
        Some(&commit_sha),
    )
    .await?
    {
        Some(crate::repository_workflows::PipelineFile::Parsed { config, .. }) => Some(config),
        _ => None,
    };
    let (config_snapshot, approval_required) = snapshot_for_unattended_build(
        pool,
        &project_id,
        pipeline_id,
        &pipeline,
        file.as_deref(),
        pipeline.workflow.as_deref(),
        "schedule",
        "schedule",
        Some(&commit_sha),
        Some(&branch),
        (&repository_id, &repo_url),
    )
    .await;

    let now = now_unix();
    let build_id = Uuid::new_v4().to_string();
    let actor = format!("schedule: {}", schedule.cron.trim());
    let inserted = insert_build_with_retry(
        pool,
        &BuildInsertBinds {
            build_id: &build_id,
            project_id: &project_id,
            pipeline_id,
            actor: Some(&actor),
            event_type: Some("schedule"),
            trigger_ref: Some(&branch),
            commit_sha: Some(&commit_sha),
            branch: Some(&branch),
            changelog: None,
            config_snapshot: &config_snapshot.to_string(),
            webhook_id: None,
            now,
            trigger_type: "schedule",
            source_build_id: None,
            cancel_previous: pipeline.concurrency.cancel_previous,
            approval_required,
            queued_reason: "scheduled",
        },
    )
    .await?;
    if !inserted {
        return Err(conflict(
            "source_changed",
            "The project source changed while the scheduled build was being created",
        ));
    }

    announce_queued_build(pool, encryption_key, &build_id, None, approval_required).await;
    Ok(build_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_config_files::tests::{commit_files, local_pool};

    #[tokio::test]
    async fn an_oore_with_only_linux_builders_builds_android_and_says_what_it_left_out() {
        let pool = pool("{}", "{}", 30).await;
        let both = PipelineExecutionConfig {
            platforms: vec![BuildPlatform::Android, BuildPlatform::Ios],
            ..Default::default()
        };
        let settle = async |config: &PipelineExecutionConfig, selected: Option<&str>| {
            let mut snapshot = serde_json::json!({ "runs_on": build_scheduling_labels(config) });
            if let Some(selected) = selected {
                snapshot["selected_platforms"] = serde_json::json!([selected]);
            }
            settle_for_linux(&pool, &mut snapshot, config)
                .await
                .unwrap();
            snapshot
        };

        // A Mac is connected: the build waits for it, as before.
        let snapshot = settle(&both, None).await;
        assert_eq!(snapshot["runs_on"], serde_json::json!(["macos"]));
        assert!(snapshot.get("platform_note").is_none());

        exec(&pool, "UPDATE runners SET labels = '[\"linux\"]'").await;
        let snapshot = settle(&both, None).await;
        assert_eq!(snapshot["runs_on"], serde_json::json!(["linux"]));
        assert_eq!(
            snapshot["selected_platforms"],
            serde_json::json!(["android"])
        );
        let note = snapshot["platform_note"].as_str().unwrap();
        assert!(
            note.starts_with("Android only: iOS needs a Mac runner"),
            "{note}"
        );
        assert_eq!(
            with_platform_note("build created", &snapshot),
            format!("build created. {note}")
        );

        // Asked for Android alone: nothing was left out.
        let snapshot = settle(&both, Some("android")).await;
        assert_eq!(snapshot["runs_on"], serde_json::json!(["linux"]));
        assert!(snapshot.get("platform_note").is_none());

        // The pipeline knows of Android alone, and its file may ask for more.
        let android = PipelineExecutionConfig {
            platforms: vec![BuildPlatform::Android],
            ..Default::default()
        };
        let snapshot = settle(&android, None).await;
        assert_eq!(
            snapshot["selected_platforms"],
            serde_json::json!(["android"])
        );
        assert!(snapshot.get("platform_note").is_none());

        // Nobody has joined yet: whoever does first decides.
        exec(&pool, "DELETE FROM runners").await;
        let snapshot = settle(&both, None).await;
        assert_eq!(snapshot["runs_on"], serde_json::json!(["macos"]));
        assert_eq!(snapshot[ANY_RUNNER], true);
        exec(
            &pool,
            "INSERT INTO runners (id, name, token_hash, status, labels, created_at, updated_at) \
             VALUES ('lin', 'linux', 'hash2', 'online', '[\"linux\"]', 0, 0)",
        )
        .await;

        // Nothing here builds on Linux, and a named machine is the user's choice.
        let snapshot = settle(&both, Some("ios")).await;
        assert_eq!(snapshot["runs_on"], serde_json::json!(["macos"]));
        let labelled = PipelineExecutionConfig {
            runs_on: vec!["release".to_string()],
            ..both.clone()
        };
        let snapshot = settle(&labelled, None).await;
        assert!(snapshot.get("selected_platforms").is_none());
    }

    #[tokio::test]
    async fn waiting_builds_go_to_linux_once_it_is_all_there_is() {
        let pool = pool("{}", "{}", 30).await;
        exec(&pool, "UPDATE runners SET labels = '[\"macos\"]'").await;
        let queue = async |id: &str, platforms: &[&str], more: serde_json::Value| {
            let mut snapshot = serde_json::json!({
                "runs_on": ["macos"],
                "repository_id": "r1",
                "ui_execution_config": { "platforms": platforms },
            });
            for (key, value) in more.as_object().unwrap() {
                snapshot[key] = value.clone();
            }
            sqlx::query(
                "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
                     config_snapshot, queued_at, created_at, updated_at) \
                 VALUES (?1, 'p1', 'pl1', (SELECT COUNT(*) + 1 FROM builds), 'queued', 'manual', ?2, 0, 0, 0)",
            )
            .bind(id)
            .bind(snapshot.to_string())
            .execute(&pool)
            .await
            .unwrap();
        };
        let none = serde_json::json!({});
        let early = serde_json::json!({ ANY_RUNNER: true });
        let android_picked = serde_json::json!({ "selected_platforms": ["android"] });
        queue("android", &["android", "ios"], android_picked.clone()).await;
        queue("both", &["android", "ios"], none.clone()).await;
        queue("both-early", &["android", "ios"], early.clone()).await;
        queue("gated-early", &["android", "ios"], early.clone()).await;
        exec(
            &pool,
            "UPDATE builds SET approval_state = 'pending' WHERE id = 'gated-early'",
        )
        .await;
        queue("ios-early", &["ios"], early.clone()).await;
        queue("running", &["android", "ios"], android_picked).await;
        exec(
            &pool,
            "UPDATE builds SET status = 'running' WHERE id = 'running'",
        )
        .await;
        exec(
            &pool,
            "INSERT INTO runners (id, name, token_hash, status, labels, created_at, updated_at) \
             VALUES ('lin', 'linux', 'hash2', 'online', '[\"linux\"]', 0, 0)",
        )
        .await;
        let on_linux = async || -> Vec<String> {
            sqlx::query_scalar(
                "SELECT id FROM builds \
                 WHERE json_extract(config_snapshot, '$.runs_on') = '[\"linux\"]' ORDER BY id",
            )
            .fetch_all(&pool)
            .await
            .unwrap()
        };

        // A Mac is registered, connected or not: everything waits for it.
        settle_waiting_builds(&pool, "lin").await.unwrap();
        assert!(on_linux().await.is_empty());

        // The last Mac is removed. What it would have built for iOS as well
        // still waits for one, unless there never was one.
        exec(&pool, "DELETE FROM runners WHERE id = 'run1'").await;
        settle_waiting_builds(&pool, "lin").await.unwrap();
        settle_waiting_builds(&pool, "lin").await.unwrap();
        assert_eq!(on_linux().await, ["android", "both-early"]);
        let events: Vec<(String, String)> =
            sqlx::query_as("SELECT build_id, reason FROM build_events ORDER BY build_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(events.len(), 2, "one event for each move: {events:?}");
        assert_eq!(
            events[0].1,
            "Moved to a Linux runner: no Mac runner is connected"
        );
        assert!(
            events[1].1.contains("Android only: iOS needs a Mac runner"),
            "{events:?}"
        );

        // A build that waits for approval settles once it has it.
        exec(&pool, "UPDATE builds SET approval_state = 'approved'").await;
        settle_waiting_builds(&pool, "lin").await.unwrap();
        assert_eq!(on_linux().await, ["android", "both-early", "gated-early"]);
    }

    #[tokio::test]
    async fn a_rerun_waits_for_the_mac_that_was_there_when_it_was_queued() {
        let repo = tempfile::tempdir().unwrap();
        commit_files(repo.path(), &[("README.md", Some("x"))]);
        let pool = local_pool(repo.path(), false).await;
        exec(&pool, "INSERT INTO pipelines (id, project_id, name, config_path, trigger_config, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'release', '../none.yaml', '{}', 0, 0)").await;
        // Day 1: nobody has joined. The first build is queued.
        let config: PipelineExecutionConfig =
            serde_json::from_value(serde_json::json!({ "platforms": ["android", "ios"] })).unwrap();
        let mut snapshot = serde_json::json!({
            "runs_on": ["macos"], "repository_id": "r1",
            "repo_url": repo.path().to_str().unwrap(),
            "ui_execution_config": { "platforms": ["android", "ios"] },
        });
        settle_for_linux(&pool, &mut snapshot, &config)
            .await
            .unwrap();
        assert_eq!(snapshot[ANY_RUNNER], true);
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
                 config_snapshot, queued_at, created_at, updated_at) \
             VALUES ('orig', 'p1', 'pl1', 1, 'queued', 'manual', ?1, 0, 0, 0)",
        )
        .bind(snapshot.to_string())
        .execute(&pool)
        .await
        .unwrap();
        // A Mac joins and builds it for both platforms.
        exec(
            &pool,
            "INSERT INTO runners (id, name, token_hash, status, labels, created_at, updated_at) \
             VALUES ('mac', 'mac', 'hash', 'online', '[\"macos\"]', 0, 0)",
        )
        .await;
        assert!(
            crate::runners::claim_eligible_direct_runner_build(
                &pool,
                "orig",
                "mac",
                "runner:mac",
                "hash"
            )
            .await
            .unwrap()
        );
        exec(
            &pool,
            "UPDATE builds SET status = 'succeeded', runner_id = NULL WHERE id = 'orig'",
        )
        .await;
        // Weeks later, with the Mac registered, someone re-runs it.
        exec(&pool, "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
             VALUES ('wh1', 'i1', 'd1', 'check_run', '{}', 0)").await;
        let rerun = queue_rerun_by(
            &pool,
            &[0; 32],
            RerunBy::CommitCheck {
                actor: None,
                webhook_id: "wh1",
            },
            "orig".to_string(),
            None,
            None,
        )
        .await
        .unwrap();
        // The Mac is re-registered (removed, to be added again); a Linux runner polls meanwhile.
        exec(&pool, "DELETE FROM runners WHERE id = 'mac'").await;
        exec(
            &pool,
            "INSERT INTO runners (id, name, token_hash, status, labels, created_at, updated_at) \
             VALUES ('lin', 'linux', 'hash2', 'online', '[\"linux\"]', 0, 0)",
        )
        .await;
        settle_waiting_builds(&pool, "lin").await.unwrap();
        let raw: String = sqlx::query_scalar("SELECT config_snapshot FROM builds WHERE id = ?1")
            .bind(&rerun.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let after: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            after["runs_on"],
            serde_json::json!(["macos"]),
            "a build queued while a Mac existed must keep waiting for a Mac"
        );

        // Rerun while nobody is registered: the first to join takes it.
        exec(&pool, "UPDATE builds SET status = 'canceled'").await;
        exec(&pool, "DELETE FROM runners").await;
        exec(&pool, "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
             VALUES ('wh2', 'i1', 'd2', 'check_run', '{}', 0)").await;
        let again = queue_rerun_by(
            &pool,
            &[0; 32],
            RerunBy::CommitCheck {
                actor: None,
                webhook_id: "wh2",
            },
            rerun.id,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(again.config_snapshot[ANY_RUNNER], true);
    }

    async fn push_with_file(contents: &[u8]) -> (Result<usize, String>, i64) {
        let repo = tempfile::tempdir().unwrap();
        commit_files(repo.path(), &[("README.md", Some("x"))]);
        std::fs::write(repo.path().join(".oore.yaml"), contents).unwrap();
        let commit = commit_files(repo.path(), &[]);
        let pool = local_pool(repo.path(), false).await;
        exec(&pool, "INSERT INTO pipelines (id, project_id, name, config_path, trigger_config, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'release', '.oore.yaml', '{\"events\":[\"push\"],\"branches\":[\"*\"]}', 0, 0)").await;
        exec(&pool, "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
             VALUES ('wh1', 'i1', 'd1', 'push', '{}', 0)").await;
        let mut last = Ok(0);
        // The delivery and two retries.
        for _ in 0..3 {
            last = trigger_build_from_webhook(
                &pool,
                &[0; 32],
                &WebhookBuildTrigger {
                    webhook_id: "wh1",
                    integration_id: "i1",
                    repo_full_name: "app",
                    event_type: "push",
                    branch: Some("main"),
                    tag: None,
                    target_branch: None,
                    commit_sha: &commit,
                    actor: Some("octocat"),
                    changes: ChangeSet::Unknown,
                },
            )
            .await
            .map(|builds| builds.len())
            .map_err(|(status, body)| format!("{status}: {}", body.0.error));
        }
        let builds: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM builds")
            .fetch_one(&pool)
            .await
            .unwrap();
        (last, builds)
    }

    #[tokio::test]
    async fn a_push_builds_with_a_file_no_retry_can_read() {
        let big = "#".repeat(200_000);
        for (what, contents) in [
            ("invalid YAML", &b"version: 2\ntargets: [oops\n"[..]),
            ("not UTF-8", b"version: 2\n# caf\xe9\n"),
            ("too large", big.as_bytes()),
        ] {
            assert_eq!(push_with_file(contents).await, (Ok(0), 1), "{what}");
        }
    }

    async fn exec(pool: &sqlx::SqlitePool, sql: &str) {
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(pool)
            .await
            .unwrap();
    }

    async fn pool(
        trigger_config: &str,
        approval_policy: &str,
        timeout_minutes: i64,
    ) -> sqlx::SqlitePool {
        let pool = crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO integrations (id, provider, auth_mode, created_by, created_at, updated_at) \
             VALUES ('i1', 'github', 'github_app', 'u1', 0, 0)",
            "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
             VALUES ('inst1', 'i1', '42', 'acme', 0, 0)",
            "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) \
             VALUES ('r1', 'inst1', '7', 'acme/app', 0, 0)",
            "INSERT INTO projects (id, name, repository_id, created_by, created_at, updated_at) \
             VALUES ('p1', 'App', 'r1', 'u1', 0, 0)",
            "INSERT INTO runners (id, name, token_hash, status, labels, created_at, updated_at) \
             VALUES ('run1', 'mac', 'hash', 'online', '[\"macos\"]', 0, 0)",
        ])
        .await;
        sqlx::query(
            // No file can have this path, so there is none to read and the
            // trigger settings apply.
            "INSERT INTO pipelines (id, project_id, name, config_path, trigger_config, approval_policy, timeout_minutes, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'release', '../none.yaml', ?1, ?2, ?3, 0, 0)",
        )
        .bind(trigger_config)
        .bind(approval_policy)
        .bind(timeout_minutes)
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn default_pool() -> sqlx::SqlitePool {
        pool(r#"{"events":["push"]}"#, r#"{"required":false}"#, 60).await
    }

    async fn claim(pool: &sqlx::SqlitePool, build_id: &str) -> bool {
        crate::runners::claim_eligible_direct_runner_build(
            pool,
            build_id,
            "run1",
            "runner:run1",
            "hash",
        )
        .await
        .unwrap()
    }

    async fn cancel_event_reason(pool: &sqlx::SqlitePool, build_id: &str) -> Option<String> {
        sqlx::query_scalar(
            "SELECT reason FROM build_events WHERE build_id = ?1 AND to_status = 'canceled'",
        )
        .bind(build_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn deliver(
        pool: &sqlx::SqlitePool,
        delivery: &str,
        branch: Option<&str>,
        tag: Option<&str>,
        changes: ChangeSet<'_>,
    ) -> Vec<Build> {
        let webhook_id = format!("wh-{delivery}");
        sqlx::query(
            "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
             VALUES (?1, 'i1', ?2, 'push', '{}', ?3)",
        )
        .bind(&webhook_id)
        .bind(delivery)
        .bind(now_unix())
        .execute(pool)
        .await
        .unwrap();
        trigger_build_from_webhook(
            pool,
            &[0; 32],
            &WebhookBuildTrigger {
                webhook_id: &webhook_id,
                integration_id: "i1",
                repo_full_name: "acme/app",
                event_type: "push",
                branch,
                tag,
                target_branch: None,
                commit_sha: "abc123",
                actor: Some("octocat"),
                changes,
            },
        )
        .await
        .unwrap()
    }

    /// A push that waited ten minutes for its pipeline file, tried again.
    async fn deliver_late(pool: &sqlx::SqlitePool, commit: &str) -> usize {
        sqlx::query(
            "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
             VALUES ('wh-late', 'i1', 'late', 'push', '{}', ?1)",
        )
        .bind(now_unix() - 600)
        .execute(pool)
        .await
        .unwrap();
        trigger_build_from_webhook(
            pool,
            &[0; 32],
            &WebhookBuildTrigger {
                webhook_id: "wh-late",
                integration_id: "i1",
                repo_full_name: "acme/app",
                event_type: "push",
                branch: Some("main"),
                tag: None,
                target_branch: None,
                commit_sha: commit,
                actor: Some("octocat"),
                changes: ChangeSet::Unknown,
            },
        )
        .await
        .unwrap()
        .len()
    }

    /// A build of main that started a minute ago, and with it whether the
    /// late push of commit "aaaa" builds.
    async fn a_late_push_builds_after(
        trigger_type: &str,
        commit: &str,
        snapshot: serde_json::Value,
    ) -> bool {
        let pool = pool(PUSH_TO_MAIN, "{}", 60).await;
        exec(
            &pool,
            "UPDATE pipelines SET concurrency = '{\"cancel_previous\":true}'",
        )
        .await;
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, branch, commit_sha, \
                 config_snapshot, queued_at, created_at, updated_at) \
             VALUES ('other', 'p1', 'pl1', 1, 'queued', ?1, 'main', ?2, ?3, ?4, ?4, ?4)",
        )
        .bind(trigger_type)
        .bind(commit)
        .bind(snapshot.to_string())
        .bind(now_unix() - 60)
        .execute(&pool)
        .await
        .unwrap();
        let builds = deliver_late(&pool, "aaaa").await;
        let other: String = sqlx::query_scalar("SELECT status FROM builds WHERE id = 'other'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(other, "queued", "a late push cancels nothing");
        builds == 1
    }

    #[tokio::test]
    async fn a_late_push_gives_way_only_to_a_build_with_its_code_or_newer() {
        let json = |raw: &str| serde_json::from_str::<serde_json::Value>(raw).unwrap();
        for (trigger_type, commit, snapshot, builds) in [
            ("schedule", "bbbb", "{}", false),
            ("manual", "bbbb", r#"{"like_a_push":"branch"}"#, false),
            ("manual", "AAAA", r#"{"like_a_push":"commit"}"#, false),
            ("manual", "0000", r#"{"like_a_push":"commit"}"#, true),
            // A rehearsal, or some of the platforms.
            ("manual", "aaaa", r#"{"rehearsal":true}"#, true),
            (
                "manual",
                "aaaa",
                r#"{"selected_platforms":["android"]}"#,
                true,
            ),
        ] {
            assert_eq!(
                a_late_push_builds_after(trigger_type, commit, json(snapshot)).await,
                builds,
                "{trigger_type} {commit} {snapshot}"
            );
        }
    }

    #[tokio::test]
    async fn a_build_a_mac_joined_for_keeps_ios_while_the_mac_is_registered_again() {
        let pool = pool("{}", "{}", 30).await;
        exec(&pool, "DELETE FROM runners").await;
        let snapshot = serde_json::json!({
            "runs_on": ["macos"], "repository_id": "r1", ANY_RUNNER: true,
            "ui_execution_config": { "platforms": ["android", "ios"] },
        });
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
                 config_snapshot, queued_at, created_at, updated_at) \
             VALUES ('b1', 'p1', 'pl1', 1, 'queued', 'manual', ?1, 0, 0, 0)",
        )
        .bind(snapshot.to_string())
        .execute(&pool)
        .await
        .unwrap();
        let let_a_mac_decide = async || {
            let mut connection = pool.acquire().await.unwrap();
            super::let_a_mac_decide(&mut connection).await.unwrap();
        };
        let waits_since_before_any_runner = async || {
            sqlx::query_scalar::<_, bool>(
                "SELECT json_extract(config_snapshot, '$.queued_without_runners') IS NOT NULL FROM builds",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        exec(
            &pool,
            "INSERT INTO runners (id, name, token_hash, status, labels, created_at, updated_at) \
             VALUES ('lin', 'linux', 'h2', 'online', '[\"linux\"]', 0, 0)",
        )
        .await;
        let_a_mac_decide().await;
        assert!(waits_since_before_any_runner().await, "no Mac joined");
        exec(
            &pool,
            "INSERT INTO runners (id, name, token_hash, status, labels, created_at, updated_at) \
             VALUES ('mac', 'mac', 'h1', 'online', '[\"macos\"]', 0, 0)",
        )
        .await;
        let_a_mac_decide().await;
        assert!(!waits_since_before_any_runner().await);

        exec(&pool, "DELETE FROM runners WHERE id = 'mac'").await;
        settle_waiting_builds(&pool, "lin").await.unwrap();
        let runs_on: String = sqlx::query_scalar(
            "SELECT json_extract(config_snapshot, '$.runs_on') FROM builds WHERE id = 'b1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(runs_on, "[\"macos\"]");
    }

    async fn run_build_ids(
        pool: &sqlx::SqlitePool,
        where_clause: &str,
        order_by: &str,
        binds: &[String],
    ) -> Vec<String> {
        let sql = format!("SELECT id FROM builds {where_clause} ORDER BY {order_by}");
        let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        for bind in binds {
            q = q.bind(bind);
        }
        q.fetch_all(pool).await.unwrap()
    }

    #[tokio::test]
    async fn finished_build_keeps_the_runner_that_ran_it() {
        let pool = pool(PUSH_TO_MAIN, "{}", 60).await;
        let build = deliver(&pool, "d1", Some("main"), None, ChangeSet::Unknown)
            .await
            .remove(0);
        assert!(claim(&pool, &build.id).await);
        for status in [BuildStatus::Running, BuildStatus::Succeeded] {
            transition_build_with_results(
                &pool,
                &build.id,
                None,
                status,
                Some("runner:run1"),
                None,
                None,
            )
            .await
            .unwrap();
        }

        let runner_id: Option<String> =
            sqlx::query_scalar("SELECT runner_id FROM builds WHERE id = ?1")
                .bind(&build.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(runner_id, None, "a finished build revokes the runner");
        let row = sqlx::query(sqlx::AssertSqlSafe(build_list_query(
            "WHERE builds.id = ?1",
            "builds.created_at",
            1,
        )))
        .bind(&build.id)
        .bind(10)
        .bind(0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row_to_build(&row)
                .context
                .and_then(|context| context.runner_name)
                .as_deref(),
            Some("mac")
        );
    }

    #[tokio::test]
    async fn tag_build_waits_for_approval_before_a_runner_can_claim_it() {
        let pool = pool(
            r#"{"events":["push","tag_push"],"branches":["main"],"tags":["v*"]}"#,
            r#"{"required":true,"events":["tag_push"]}"#,
            60,
        )
        .await;

        let branch_builds = deliver(&pool, "d1", Some("main"), None, ChangeSet::Unknown).await;
        assert_eq!(branch_builds.len(), 1);
        assert!(branch_builds[0].approval.is_none());

        assert!(
            deliver(&pool, "d2", None, Some("nightly"), ChangeSet::Unknown)
                .await
                .is_empty()
        );
        let builds = deliver(&pool, "d3", None, Some("v1.4.0"), ChangeSet::Unknown).await;
        assert_eq!(builds.len(), 1);
        let build = &builds[0];
        assert_eq!(build.trigger_event.as_deref(), Some("tag_push"));
        assert_eq!(build.trigger_ref.as_deref(), Some("v1.4.0"));
        assert_eq!(
            build.approval.as_ref().map(|a| a.state),
            Some(BuildApprovalState::Pending)
        );
        assert!(
            !claim(&pool, &build.id).await,
            "a runner must not claim a build waiting for approval"
        );

        let (status, reason) = record_build_approval(
            &pool,
            &build.id,
            "lead@example.com",
            BuildApprovalState::Approved,
            Some("ship it"),
            100,
        )
        .await
        .unwrap();
        assert_eq!(status, "queued");
        assert_eq!(reason, "approved by lead@example.com: ship it");
        assert!(claim(&pool, &build.id).await);

        let (status, _) = record_build_approval(
            &pool,
            &build.id,
            "lead@example.com",
            BuildApprovalState::Rejected,
            None,
            101,
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn rejecting_cancels_the_build() {
        let pool = pool("{}", r#"{"required":true,"events":[]}"#, 60).await;
        let builds = deliver(&pool, "d1", Some("main"), None, ChangeSet::Unknown).await;
        let (status, _) = record_build_approval(
            &pool,
            &builds[0].id,
            "lead@example.com",
            BuildApprovalState::Rejected,
            Some("wrong branch"),
            100,
        )
        .await
        .unwrap();
        assert_eq!(status, "canceled");
        let build = load_build_row(&pool, &builds[0].id).await.unwrap();
        assert_eq!(build.status, "canceled");
        assert_eq!(build.finished_at, Some(100));
        let approval = build.approval.unwrap();
        assert_eq!(approval.state, BuildApprovalState::Rejected);
        assert_eq!(approval.reason.as_deref(), Some("wrong branch"));
    }

    #[tokio::test]
    async fn path_filters_skip_pushes_that_change_nothing_relevant() {
        let pool = pool(
            r#"{"paths":["lib/**","pubspec.yaml"],"paths_ignore":["**/*.md"]}"#,
            "{}",
            60,
        )
        .await;
        let docs = ["README.md".to_string(), "lib/README.md".to_string()];
        let code = ["lib/main.dart".to_string()];
        assert!(
            deliver(&pool, "d1", Some("main"), None, ChangeSet::Files(&docs))
                .await
                .is_empty()
        );
        assert_eq!(
            deliver(&pool, "d2", Some("main"), None, ChangeSet::Files(&code))
                .await
                .len(),
            1
        );
        assert_eq!(
            deliver(&pool, "d3", Some("main"), None, ChangeSet::Unknown)
                .await
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_superseded_build_is_notified() {
        let pool = pool("{}", "{}", 60).await;
        exec(
            &pool,
            "UPDATE pipelines SET concurrency = '{\"cancel_previous\":true}'; \
             INSERT INTO notification_channels (id, name, channel_type, enabled, created_at, updated_at) \
             VALUES ('hook', 'hook', 'webhook', 1, 0, 0)",
        )
        .await;
        let first = deliver(&pool, "d1", Some("main"), None, ChangeSet::Unknown).await;
        deliver(&pool, "d2", Some("main"), None, ChangeSet::Unknown).await;

        crate::notification_dispatch::notify_due_builds(&pool)
            .await
            .unwrap();
        let notified: Vec<(Option<String>, String)> =
            sqlx::query_as("SELECT build_id, event_type FROM notification_deliveries")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            notified,
            [(Some(first[0].id.clone()), "canceled".to_string())]
        );
    }

    #[tokio::test]
    async fn a_20_minute_pipeline_times_out_at_20_minutes() {
        let pool = pool("{}", "{}", 20).await;
        let builds = deliver(&pool, "d1", Some("main"), None, ChangeSet::Unknown).await;
        let build_id = &builds[0].id;
        assert_eq!(builds[0].config_snapshot["timeout_secs"], 1200);
        sqlx::query("UPDATE builds SET status = 'running', started_at = 1000 WHERE id = ?1")
            .bind(build_id)
            .execute(&pool)
            .await
            .unwrap();
        let scheduler = crate::scheduler::Scheduler::new(16);

        assert!(
            crate::background::time_out_overdue_builds(&pool, &scheduler, 1000 + 1199)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::background::time_out_overdue_builds(&pool, &scheduler, 1000 + 1200)
                .await
                .unwrap(),
            vec![build_id.clone()]
        );
        assert_eq!(
            load_build_row(&pool, build_id).await.unwrap().status,
            "timed_out"
        );
    }

    #[tokio::test]
    async fn a_second_retry_of_the_same_upload_is_not_created() {
        let pool = pool("{}", "{}", 60).await;
        let source = &deliver(&pool, "d1", Some("main"), None, ChangeSet::Unknown).await[0];
        let snapshot = serde_json::json!({
            "repository_id": "r1",
            "retry_steps": ["publish-play", "publish-app-store"],
        })
        .to_string();
        let insert = |build_id: &'static str| BuildInsertBinds {
            build_id,
            project_id: "p1",
            pipeline_id: "pl1",
            actor: Some("lead@example.com"),
            event_type: Some("retry"),
            trigger_ref: None,
            commit_sha: None,
            branch: None,
            changelog: None,
            config_snapshot: &snapshot,
            webhook_id: None,
            now: 10,
            trigger_type: "manual",
            source_build_id: Some(&source.id),
            cancel_previous: false,
            approval_required: false,
            queued_reason: "retry of publish-play",
        };
        // A build's first event is stored with it: a runner can claim the
        // build the moment it is there, and its events come after this one.
        let first_events = |build_id: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
                    "SELECT to_status, actor, reason FROM build_events WHERE build_id = ?1",
                )
                .bind(build_id)
                .fetch_all(&pool)
                .await
                .unwrap()
            }
        };

        assert!(
            execute_build_insert(&pool, &insert("retry1"))
                .await
                .unwrap()
        );
        assert_eq!(
            first_events("retry1").await,
            [(
                "queued".to_string(),
                Some("lead@example.com".to_string()),
                Some("retry of publish-play".to_string())
            )]
        );
        assert!(
            !execute_build_insert(&pool, &insert("retry2"))
                .await
                .unwrap()
        );
        assert!(first_events("retry2").await.is_empty());
        assert_eq!(
            crate::step_retry::active_retry(&pool, &source.id, &["publish-app-store".to_string()])
                .await
                .unwrap()
                .map(|(id, _)| id)
                .as_deref(),
            Some("retry1")
        );

        exec(
            &pool,
            "UPDATE builds SET status = 'failed' WHERE id = 'retry1'",
        )
        .await;
        assert!(
            execute_build_insert(&pool, &insert("retry2"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn manual_build_is_rejected_when_the_play_secret_is_missing() {
        let pool = pool("{}", "{}", 60).await;
        require_google_play_secret(&pool, "p1", "pl1")
            .await
            .expect("no Google Play settings");

        exec(
            &pool,
            "INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, created_at, updated_at) \
             VALUES ('t1', 'pl1', 'google_play', 1, \
             '{\"enabled\":true,\"service_account_secret\":\"PLAY\",\"track\":\"internal\"}', 0, 0)",
        )
        .await;
        let (status, Json(error)) = require_google_play_secret(&pool, "p1", "pl1")
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error.code, "publish_secret_missing");
        assert!(error.error.contains("PLAY"));

        exec(
            &pool,
            "INSERT INTO secrets (id, scope, name, value_encrypted, created_at, updated_at) \
             VALUES ('s1', 'instance', 'PLAY', 'ciphertext', 0, 0)",
        )
        .await;
        require_google_play_secret(&pool, "p1", "pl1")
            .await
            .expect("secret is set");
    }

    #[tokio::test]
    async fn a_pending_build_that_ends_is_no_longer_waiting_for_approval() {
        let pool = pool("{}", r#"{"required":true,"events":[]}"#, 60).await;
        exec(
            &pool,
            "UPDATE pipelines SET concurrency = '{\"cancel_previous\":true}'",
        )
        .await;

        let canceled = deliver(&pool, "d1", Some("main"), None, ChangeSet::Unknown).await;
        transition_build(&pool, &canceled[0].id, BuildStatus::Canceled, None, None)
            .await
            .unwrap();
        let build = load_build_row(&pool, &canceled[0].id).await.unwrap();
        assert_eq!(build.status, "canceled");
        assert!(build.approval.is_none());

        let first = deliver(&pool, "d2", Some("main"), None, ChangeSet::Unknown).await;
        let second = deliver(&pool, "d3", Some("main"), None, ChangeSet::Unknown).await;
        let superseded = load_build_row(&pool, &first[0].id).await.unwrap();
        assert_eq!(superseded.status, "canceled");
        assert!(superseded.approval.is_none());
        let replaced_by = superseded
            .superseded_by
            .expect("names the build that replaced it");
        assert_eq!(replaced_by.id, second[0].id);
        assert_eq!(replaced_by.build_number, second[0].build_number);
        assert_eq!(
            second[0].approval.as_ref().map(|a| a.state),
            Some(BuildApprovalState::Pending)
        );

        sqlx::query("UPDATE builds SET status = 'failed' WHERE id = ?1")
            .bind(&second[0].id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            load_build_row(&pool, &second[0].id)
                .await
                .unwrap()
                .approval
                .is_none()
        );
        let requested_at: Option<i64> =
            sqlx::query_scalar("SELECT approval_requested_at FROM builds WHERE id = ?1")
                .bind(&second[0].id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(requested_at.is_some());
    }

    #[tokio::test]
    async fn an_age_limit_beyond_any_date_shows_no_removal_date() {
        let pool = default_pool().await;
        for statement in [
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
             queued_at, finished_at, created_at, updated_at) \
             VALUES ('b1', 'p1', 'pl1', 1, 'succeeded', 'manual', 0, 100, 0, 0)",
            "INSERT INTO retention_policy (id, enabled, max_age_days, cleanup_target, created_at, updated_at) \
             VALUES (1, 1, 30, 'full', 0, 0)",
        ] {
            exec(&pool, statement).await;
        }
        let removed_at = async || {
            build_retention(&pool, "b1")
                .await
                .unwrap()
                .unwrap()
                .expires_at
        };
        assert_eq!(removed_at().await, Some(100 + 30 * 86_400));
        // Stored before the API refused such a number.
        exec(
            &pool,
            "UPDATE retention_policy SET max_age_days = 9223372036854775807",
        )
        .await;
        assert_eq!(removed_at().await, None);
    }

    #[tokio::test]
    async fn approval_requests_expire_after_the_policy_window() {
        let pool = pool("{}", r#"{"required":true,"events":[]}"#, 60).await;
        let scheduler = crate::scheduler::Scheduler::new(16);
        let mut events = scheduler.subscribe_events();
        let builds = deliver(&pool, "d1", Some("main"), None, ChangeSet::Unknown).await;
        let build_id = &builds[0].id;
        let requested_at = builds[0].approval.as_ref().unwrap().requested_at;
        let week = 7 * 24 * 3600;

        assert!(
            crate::background::expire_pending_approvals(&pool, &scheduler, requested_at + week - 1)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::background::expire_pending_approvals(&pool, &scheduler, requested_at + week)
                .await
                .unwrap(),
            vec![build_id.clone()]
        );
        let build = load_build_row(&pool, build_id).await.unwrap();
        assert_eq!(build.status, "canceled");
        assert!(build.approval.is_none());
        assert_eq!(
            cancel_event_reason(&pool, build_id).await.as_deref(),
            Some("approval request expired after 7 days")
        );
        let event = events.recv().await.unwrap();
        assert_eq!(
            (event.build_id.as_str(), event.to_status.as_str()),
            (build_id.as_str(), "canceled")
        );

        exec(
            &pool,
            "UPDATE pipelines SET approval_policy = '{\"required\":true,\"expires_after_hours\":2}'",
        )
        .await;
        let builds = deliver(&pool, "d2", Some("main"), None, ChangeSet::Unknown).await;
        let requested_at = builds[0].approval.as_ref().unwrap().requested_at;
        assert_eq!(
            crate::background::expire_pending_approvals(&pool, &scheduler, requested_at + 7200)
                .await
                .unwrap(),
            vec![builds[0].id.clone()]
        );
        assert_eq!(
            cancel_event_reason(&pool, &builds[0].id).await.as_deref(),
            Some("approval request expired after 2 hours")
        );
    }

    #[test]
    fn a_page_shows_the_total_only_when_it_holds_the_last_build() {
        assert_eq!(total_from_page(0, 50, 0), Some(0));
        assert_eq!(total_from_page(49, 50, 100), Some(149));
        // More may follow, or the page starts after the last one.
        assert_eq!(total_from_page(50, 50, 0), None);
        assert_eq!(total_from_page(0, 50, 100), None);
    }

    #[tokio::test]
    async fn build_search_matches_number_branch_commit_pipeline_and_project() {
        let pool = default_pool().await;
        for (id, number, branch, sha) in [
            ("b1", 12, Some("feature/stripe_v3"), Some("ABC1234def")),
            ("b2", 120, Some("main"), Some("0f0f0f0")),
            ("b3", 7, None, None),
        ] {
            sqlx::query(
                "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, branch, commit_sha, queued_at, created_at, updated_at) \
                 VALUES (?1, 'p1', 'pl1', ?2, 'queued', 'manual', ?3, ?4, 0, 0, 0)",
            )
            .bind(id)
            .bind(number)
            .bind(branch)
            .bind(sha)
            .execute(&pool)
            .await
            .unwrap();
        }

        exec(
            &pool,
            "UPDATE builds SET commit_title = 'Fix 100% crash when the cart_view is empty', \
             commit_author = 'Mina Örn', version_name = '2.5.0' WHERE id = 'b2'",
        )
        .await;

        for (query, expected) in [
            ("#12", &["b1"][..]),
            ("CRASH when", &["b2"]),
            ("mina", &["b2"]),
            ("Örn", &["b2"]),
            ("2.5", &["b2"]),
            ("5.0", &[]),
            ("100%", &["b2"]),
            ("0% c_ash", &[]),
            ("cartxview", &[]),
            ("cart_view", &["b2"]),
            ("120", &["b2"]),
            ("STRIPE", &["b1"]),
            ("abc123", &["b1"]),
            ("1234", &[]),
            ("stripe_v", &["b1"]),
            ("stripe%v", &[]),
            ("relea", &["b1", "b2", "b3"]),
            ("app", &["b1", "b2", "b3"]),
        ] {
            let mut binds = Vec::new();
            let cond = build_search_condition(query, &mut binds);
            assert_eq!(
                run_build_ids(&pool, &format!("WHERE {cond}"), "id", &binds).await,
                expected,
                "query={query}"
            );
        }
    }

    async fn insert_filter_builds(pool: &sqlx::SqlitePool) {
        exec(
            pool,
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) VALUES ('p2', 'Other', 'u1', 0, 0); \
             INSERT INTO pipelines (id, project_id, name, created_at, updated_at) VALUES ('pl2', 'p2', 'nightly', 0, 0)",
        )
        .await;
        for (id, project, pipeline, number, trigger_type, event, actor, created_at) in [
            (
                "push",
                "p1",
                "pl1",
                1,
                "webhook",
                Some("push"),
                Some("octocat"),
                100,
            ),
            (
                "pr",
                "p1",
                "pl1",
                2,
                "webhook",
                Some("pull_request"),
                Some("hubot"),
                200,
            ),
            (
                "tag",
                "p1",
                "pl1",
                3,
                "webhook",
                Some("tag_push"),
                Some("octocat"),
                300,
            ),
            (
                "manual",
                "p1",
                "pl1",
                4,
                "manual",
                None,
                Some("lead@example.com"),
                400,
            ),
            (
                "rerun",
                "p1",
                "pl1",
                5,
                "manual",
                Some("rerun"),
                Some("lead@example.com"),
                500,
            ),
            (
                "nightly",
                "p2",
                "pl2",
                1,
                "schedule",
                Some("schedule"),
                None,
                600,
            ),
            (
                "hidden",
                "p2",
                "pl2",
                2,
                "webhook",
                Some("push"),
                Some("stranger"),
                700,
            ),
        ] {
            sqlx::query(
                "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, trigger_event, trigger_actor, queued_at, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, 'succeeded', ?5, ?6, ?7, ?8, ?8, ?8)",
            )
            .bind(id)
            .bind(project)
            .bind(pipeline)
            .bind(number)
            .bind(trigger_type)
            .bind(event)
            .bind(actor)
            .bind(created_at)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn listed(
        pool: &sqlx::SqlitePool,
        params: &ListBuildsQuery,
        viewer: Option<&str>,
    ) -> Vec<String> {
        let (conditions, binds) = build_list_conditions(params, viewer).unwrap();
        run_build_ids(pool, &where_sql(&conditions), "created_at", &binds).await
    }

    #[tokio::test]
    async fn mine_lists_own_builds_and_pinned_apps() {
        let pool = default_pool().await;
        insert_filter_builds(&pool).await;
        let query_mine = || async {
            let (mut conditions, mut binds) =
                build_list_conditions(&ListBuildsQuery::default(), None).unwrap();
            push_mine_scope("u1", "lead@example.com", &mut conditions, &mut binds);
            run_build_ids(&pool, &where_sql(&conditions), "created_at", &binds).await
        };

        assert_eq!(query_mine().await, ["manual", "rerun"]);
        exec(
            &pool,
            "INSERT INTO user_favorite_projects (user_id, project_id, created_at) VALUES ('u1', 'p2', 0)",
        )
        .await;
        assert_eq!(query_mine().await, ["manual", "rerun", "nightly", "hidden"]);
    }

    #[tokio::test]
    async fn builds_filter_by_trigger_kind() {
        let pool = default_pool().await;
        insert_filter_builds(&pool).await;
        let by = |trigger: &str| ListBuildsQuery {
            trigger: Some(trigger.to_string()),
            ..Default::default()
        };

        for (trigger, expected) in [
            ("push", &["push", "hidden"][..]),
            ("pull_request", &["pr"]),
            ("tag_push", &["tag"]),
            ("manual", &["manual", "rerun"]),
            ("schedule", &["nightly"]),
            ("schedule, pull_request,schedule", &["pr", "nightly"]),
            (" , ", &[]),
        ] {
            assert_eq!(listed(&pool, &by(trigger), None).await, expected);
        }

        // An API token started this one.
        sqlx::query("UPDATE builds SET trigger_token_id = 't1' WHERE id = 'rerun'")
            .execute(&pool)
            .await
            .unwrap();
        for (trigger, expected) in [
            ("api", &["rerun"][..]),
            ("manual", &["manual"]),
            ("manual,api", &["manual", "rerun"]),
            ("api,schedule", &["rerun", "nightly"]),
        ] {
            assert_eq!(listed(&pool, &by(trigger), None).await, expected);
        }

        for (id, number, event) in [
            ("gl-push", 8, "Push Hook"),
            ("gl-mr", 9, "Merge Request Hook"),
        ] {
            sqlx::query(
                "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, trigger_event, queued_at, created_at, updated_at) \
                 VALUES (?1, 'p1', 'pl1', ?2, 'succeeded', 'webhook', ?3, 800, 800, 800)",
            )
            .bind(id)
            .bind(number)
            .bind(event)
            .execute(&pool)
            .await
            .unwrap();
        }
        assert_eq!(
            listed(&pool, &by("push"), None).await,
            ["push", "hidden", "gl-push"]
        );
        assert_eq!(
            listed(&pool, &by("pull_request"), None).await,
            ["pr", "gl-mr"]
        );

        let error = build_list_conditions(&by("push,cron"), None).unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert!(error.1.error.contains("cron"), "{}", error.1.error);
    }

    #[tokio::test]
    async fn builds_filter_by_actor_and_creation_time() {
        let pool = default_pool().await;
        insert_filter_builds(&pool).await;
        exec(
            &pool,
            "UPDATE builds SET commit_sha = 'ABCDEF1234567890' WHERE id = 'push'",
        )
        .await;

        for (query, expected) in [
            (
                ListBuildsQuery {
                    actor: Some(" octocat ".to_string()),
                    ..Default::default()
                },
                &["push", "tag"][..],
            ),
            (
                ListBuildsQuery {
                    created_after: Some(200),
                    created_before: Some(500),
                    ..Default::default()
                },
                &["pr", "tag", "manual"],
            ),
            (
                ListBuildsQuery {
                    trigger: Some("push,tag_push".to_string()),
                    actor: Some("octocat".to_string()),
                    created_after: Some(150),
                    ..Default::default()
                },
                &["tag"],
            ),
            (
                ListBuildsQuery {
                    commit_sha: Some("abcdef1".to_string()),
                    ..Default::default()
                },
                &["push"],
            ),
        ] {
            assert_eq!(listed(&pool, &query, None).await, expected);
        }

        for invalid in [
            ListBuildsQuery {
                commit_sha: Some("abcdef".to_string()),
                ..Default::default()
            },
            ListBuildsQuery {
                commit_sha: Some("abcdefg".to_string()),
                ..Default::default()
            },
            ListBuildsQuery {
                created_after: Some(500),
                created_before: Some(500),
                ..Default::default()
            },
            ListBuildsQuery {
                created_before: Some(-1),
                ..Default::default()
            },
            ListBuildsQuery {
                actor: Some("a".repeat(321)),
                ..Default::default()
            },
        ] {
            let error = build_list_conditions(&invalid, None).unwrap_err();
            assert_eq!(error.0, StatusCode::BAD_REQUEST, "{}", error.1.error);
        }
    }

    #[tokio::test]
    async fn filters_and_actors_stay_inside_the_viewers_projects() {
        let pool = default_pool().await;
        insert_filter_builds(&pool).await;
        exec(
            &pool,
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u2', 'dev@example.com', 'sub2', 'developer', 0, 0); \
             INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
             VALUES ('m1', 'p1', 'u2', 'developer', 'u1', 0, 0)",
        )
        .await;

        assert_eq!(
            listed(
                &pool,
                &ListBuildsQuery {
                    trigger: Some("push".to_string()),
                    ..Default::default()
                },
                Some("u2")
            )
            .await,
            ["push"]
        );
        assert!(
            listed(
                &pool,
                &ListBuildsQuery {
                    actor: Some("stranger".to_string()),
                    ..Default::default()
                },
                Some("u2")
            )
            .await
            .is_empty()
        );

        let all = ListBuildActorsQuery::default();
        assert_eq!(
            query_build_actors(&pool, &all, None).await.unwrap(),
            ["stranger", "lead@example.com", "octocat", "hubot"]
        );
        assert_eq!(
            query_build_actors(&pool, &all, Some("u2")).await.unwrap(),
            ["lead@example.com", "octocat", "hubot"]
        );
        // A token limited to one app lists only that app's people.
        let grant = crate::session::TokenGrant {
            id: "t1".to_string(),
            name: "one app".to_string(),
            abilities: Vec::new(),
            project_ids: vec!["p1".to_string()],
            approval_abilities: Vec::new(),
            abilities_chosen: true,
            mcp_only: false,
        };
        assert_eq!(
            crate::session::scope_request(
                Some(Arc::new(grant)),
                Arc::default(),
                query_build_actors(&pool, &all, None)
            )
            .await
            .unwrap(),
            ["lead@example.com", "octocat", "hubot"]
        );
        let search = ListBuildActorsQuery {
            project_id: Some("p1".to_string()),
            q: Some("OCTO".to_string()),
            limit: Some(5),
        };
        assert_eq!(
            query_build_actors(&pool, &search, None).await.unwrap(),
            ["octocat"]
        );
    }

    async fn page_plan(pool: &sqlx::SqlitePool, params: &ListBuildsQuery) -> Vec<String> {
        let (conditions, binds) = build_list_conditions(params, None).unwrap();
        let order_by = build_order_clause(None, None).unwrap();
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            build_list_query(&where_sql(&conditions), &order_by, binds.len())
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for bind in &binds {
            query = query.bind(bind);
        }
        query
            .bind(20_i64)
            .bind(0_i64)
            .fetch_all(pool)
            .await
            .unwrap()
            .iter()
            .map(|row| row.get("detail"))
            .collect()
    }

    #[tokio::test]
    async fn builds_pages_read_an_index_in_page_order() {
        let pool = default_pool().await;
        for (params, index) in [
            (ListBuildsQuery::default(), "idx_builds_created_at"),
            (
                ListBuildsQuery {
                    trigger: Some("manual".to_string()),
                    ..Default::default()
                },
                "idx_builds_trigger_type",
            ),
            (
                ListBuildsQuery {
                    actor: Some("octocat".to_string()),
                    ..Default::default()
                },
                "idx_builds_trigger_actor",
            ),
        ] {
            let plan = page_plan(&pool, &params).await;
            assert!(plan.iter().any(|d| d.contains(index)), "{index}: {plan:?}");
            assert!(
                !plan.iter().any(|d| d.contains("TEMP B-TREE")),
                "{index} sorts the whole set: {plan:?}"
            );
        }
    }

    #[tokio::test]
    async fn status_and_branch_pages_read_the_page_indexes() {
        let pool = default_pool().await;
        let by = |status: Option<&str>, branch: Option<&str>, project_id: Option<&str>| {
            ListBuildsQuery {
                status: status.map(str::to_string),
                branch: branch.map(str::to_string),
                project_id: project_id.map(str::to_string),
                ..Default::default()
            }
        };
        let two = Some("failed,timed_out");
        for (params, index, searches) in [
            (by(Some("failed"), None, None), "idx_builds_status_page", 1),
            (by(two, None, None), "idx_builds_status_page", 2),
            (by(None, Some("main"), None), "idx_builds_branch_page", 1),
            (by(two, Some("main"), None), "idx_builds_branch_page", 1),
            // An app has fewer builds than a status or a branch.
            (by(two, None, Some("p1")), "_page", 0),
            (by(two, Some("main"), Some("p1")), "_page", 0),
        ] {
            let (mut conditions, mut binds) = build_list_conditions(&params, None).unwrap();
            if reads_page_index(&params) {
                conditions.push(PAGE_INDEX_CONDITION.to_string());
            }
            let order_by = build_order_clause(None, None).unwrap();
            let mut page = where_sql(&conditions);
            if let Some(merged) = merged_status_page(&params, &page, &order_by, 20, 0, &mut binds) {
                page = merged;
            }
            let sql = build_list_query(&page, &order_by, binds.len());
            let mut query = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")));
            for bind in &binds {
                query = query.bind(bind);
            }
            let plan: Vec<String> = query
                .bind(20_i64)
                .bind(0_i64)
                .fetch_all(&pool)
                .await
                .unwrap()
                .iter()
                .map(|row| row.get("detail"))
                .collect();
            let found = plan.iter().filter(|d| d.contains(index)).count();
            assert_eq!(found, searches, "{index}: {plan:?}");
        }
    }

    /// Many builds of `p1`, whose few builds of `pl2` and few queued ones are
    /// the oldest.
    async fn long_history() -> sqlx::SqlitePool {
        let pool = default_pool().await;
        add_pipeline(&pool, "pl2", None, "{}").await;
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60) \
             INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
               branch, queued_at, created_at, updated_at) \
             SELECT printf('h%02d', i), 'p1', CASE WHEN i <= 3 THEN 'pl2' ELSE 'pl1' END, 100 + i, \
               CASE WHEN i <= 2 THEN 'queued' ELSE 'succeeded' END, 'manual', 'main', i, 1000 + i / 3, i \
             FROM n",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    /// The `list_builds` page with and without the page index condition, and
    /// the plan of the first.
    async fn app_page(
        pool: &sqlx::SqlitePool,
        params: &ListBuildsQuery,
    ) -> (Vec<String>, Vec<String>, Vec<String>) {
        let order_by =
            build_order_clause(params.sort.as_deref(), params.direction.as_deref()).unwrap();
        let (mut conditions, binds) = build_list_conditions(params, None).unwrap();
        let plain = build_list_query(&where_sql(&conditions), &order_by, binds.len());
        if reads_page_index(params) || reads_app_page_index(params, &order_by) {
            conditions.push(PAGE_INDEX_CONDITION.to_string());
        }
        let page = build_list_query(&where_sql(&conditions), &order_by, binds.len());
        let mut answers = Vec::new();
        for (sql, column) in [
            (page.clone(), "id"),
            (plain, "id"),
            (format!("EXPLAIN QUERY PLAN {page}"), "detail"),
        ] {
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for bind in &binds {
                query = query.bind(bind);
            }
            answers.push(
                query
                    .bind(params.limit.unwrap_or(20))
                    .bind(params.offset.unwrap_or(0))
                    .fetch_all(pool)
                    .await
                    .unwrap()
                    .iter()
                    .map(|row| row.get(column))
                    .collect::<Vec<String>>(),
            );
        }
        let plan = answers.pop().unwrap();
        let plain = answers.pop().unwrap();
        (answers.pop().unwrap(), plain, plan)
    }

    #[tokio::test]
    async fn an_app_or_pipeline_page_reads_its_index_and_lists_the_same_builds() {
        let pool = long_history().await;
        let app = ListBuildsQuery {
            project_id: Some("p1".to_string()),
            ..Default::default()
        };
        let pipeline = ListBuildsQuery {
            pipeline_id: Some("pl1".to_string()),
            ..Default::default()
        };
        let both = ListBuildsQuery {
            project_id: Some("p1".to_string()),
            pipeline_id: Some("pl2".to_string()),
            ..Default::default()
        };
        let next = ListBuildsQuery {
            pipeline_id: Some("pl1".to_string()),
            created_after: Some(1005),
            created_before: Some(1015),
            ..Default::default()
        };
        for (params, index) in [
            (&app, "idx_builds_project_page (project_id=?"),
            (&pipeline, "idx_builds_pipeline_page (pipeline_id=?"),
            // A pipeline has fewer builds than its app.
            (&both, "idx_builds_pipeline_page (pipeline_id=?"),
            (&next, "idx_builds_pipeline_page (pipeline_id=?"),
        ] {
            for (direction, limit, offset) in [("desc", 20, 0), ("asc", 7, 11), ("desc", 200, 0)] {
                let params = ListBuildsQuery {
                    direction: Some(direction.to_string()),
                    limit: Some(limit),
                    offset: Some(offset),
                    ..(*params).clone()
                };
                let (page, plain, plan) = app_page(&pool, &params).await;
                assert_eq!(page, plain);
                assert!(plan.iter().any(|d| d.contains(index)), "{index}: {plan:?}");
                assert!(!plan.iter().any(|d| d.contains("TEMP B-TREE")), "{plan:?}");
            }
        }
        let (newest, ..) = app_page(&pool, &app).await;
        assert_eq!(newest[..4], ["h60", "h59", "h58", "h57"]);
    }

    /// Reading an app in page order looks at all of it when few builds match.
    #[tokio::test]
    async fn another_filter_on_an_app_does_not_walk_it_in_page_order() {
        let pool = long_history().await;
        let app = || ListBuildsQuery {
            project_id: Some("p1".to_string()),
            ..Default::default()
        };
        let text = |value: &str| Some(value.to_string());
        #[rustfmt::skip]
        let filtered = [
            ListBuildsQuery { status: text("queued"), ..app() },
            ListBuildsQuery { branch: text("main"), ..app() },
            ListBuildsQuery { workflow: text("release"), ..app() },
            ListBuildsQuery { trigger: text("manual"), ..app() },
            ListBuildsQuery { actor: text("octocat"), ..app() },
            ListBuildsQuery { commit_sha: text("abcdef0"), ..app() },
            ListBuildsQuery { mine: Some(true), ..app() },
            ListBuildsQuery { q: text("main"), ..app() },
            ListBuildsQuery { sort: text("status"), ..app() },
        ];
        for params in &filtered {
            let (page, plain, plan) = app_page(&pool, params).await;
            assert_eq!(page, plain);
            assert!(!plan.iter().any(|d| d.contains("_page")), "{plan:?}");
        }
    }

    async fn add_pipeline(
        pool: &sqlx::SqlitePool,
        id: &str,
        workflow: Option<&str>,
        trigger_config: &str,
    ) {
        sqlx::query(
            "INSERT INTO pipelines (id, project_id, name, config_path, trigger_config, workflow, created_at, updated_at) \
             VALUES (?1, 'p1', ?1, '.oore.yaml', ?2, ?3, 0, 0)",
        )
        .bind(id)
        .bind(trigger_config)
        .bind(workflow)
        .execute(pool)
        .await
        .unwrap();
    }

    struct Revision<'a> {
        event_type: &'a str,
        branch: Option<&'a str>,
        tag: Option<&'a str>,
        target_branch: Option<&'a str>,
        changes: ChangeSet<'a>,
    }

    impl<'a> Revision<'a> {
        fn push(branch: &'a str) -> Self {
            Self::push_changes(branch, ChangeSet::Unknown)
        }
        fn push_changes(branch: &'a str, changes: ChangeSet<'a>) -> Self {
            Self {
                event_type: "push",
                branch: Some(branch),
                tag: None,
                target_branch: None,
                changes,
            }
        }
        fn tag(tag: &'a str) -> Self {
            Self {
                event_type: "push",
                branch: None,
                tag: Some(tag),
                target_branch: None,
                changes: ChangeSet::Unknown,
            }
        }
        fn pr(branch: &'a str, target_branch: Option<&'a str>) -> Self {
            Self {
                event_type: "pull_request",
                branch: Some(branch),
                tag: None,
                target_branch,
                changes: ChangeSet::Unknown,
            }
        }
    }

    /// Pipelines that build `revision` of `commit`, sorted.
    async fn built(pool: &sqlx::SqlitePool, commit: &str, revision: Revision<'_>) -> Vec<String> {
        let webhook_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, payload, received_at) \
             VALUES (?1, 'i1', ?1, ?2, '{}', 0)",
        )
        .bind(&webhook_id)
        .bind(revision.event_type)
        .execute(pool)
        .await
        .unwrap();
        let builds = trigger_build_from_webhook(
            pool,
            &[0; 32],
            &WebhookBuildTrigger {
                webhook_id: &webhook_id,
                integration_id: "i1",
                repo_full_name: "app",
                event_type: revision.event_type,
                branch: revision.branch,
                tag: revision.tag,
                target_branch: revision.target_branch,
                commit_sha: commit,
                actor: Some("octocat"),
                changes: revision.changes,
            },
        )
        .await
        .unwrap();
        let mut pipelines: Vec<String> = builds
            .iter()
            .map(|build| match snapshot_workflow(&build.config_snapshot) {
                Some(workflow) => format!("{}:{workflow}", build.pipeline_id),
                None => build.pipeline_id.clone(),
            })
            .collect();
        pipelines.sort();
        pipelines
    }

    const V2_FILE: &str = "version: 2\ntargets:\n  android:\n    build: flutter build apk\nworkflows:\n  adhoc:\n    on:\n      pull_request: { branches: [main] }\n  release:\n    on:\n      push: { branches: [main] }\n      tag: v*\n      paths: [lib/]\n";
    const PUSH_TO_MAIN: &str = r#"{"events":["push"],"branches":["main"]}"#;

    #[tokio::test]
    async fn a_v2_file_on_decides_which_workflows_build() {
        let repo = tempfile::tempdir().unwrap();
        let commit = commit_files(repo.path(), &[(".oore.yaml", Some(V2_FILE))]);
        let pool = local_pool(repo.path(), false).await;
        add_pipeline(&pool, "adhoc", Some("adhoc"), PUSH_TO_MAIN).await;
        add_pipeline(&pool, "release", Some("release"), PUSH_TO_MAIN).await;
        add_pipeline(&pool, "fanout", None, PUSH_TO_MAIN).await;

        let lib = ["lib/main.dart".to_string()];
        let docs = ["README.md".to_string()];
        for (revision, expected) in [
            (
                Revision::pr("feature/login", Some("main")),
                &["adhoc:adhoc", "fanout:adhoc"][..],
            ),
            (Revision::pr("feature/login", Some("develop")), &[]),
            (
                Revision::tag("v1.2.0"),
                &["fanout:release", "release:release"],
            ),
            (Revision::tag("nightly"), &[]),
            (
                Revision::push_changes("main", ChangeSet::Files(&lib)),
                &["fanout:release", "release:release"],
            ),
            (Revision::push_changes("main", ChangeSet::Files(&docs)), &[]),
            (
                Revision::push_changes("feature/x", ChangeSet::Files(&lib)),
                &[],
            ),
        ] {
            assert_eq!(built(&pool, &commit, revision).await, expected);
        }
    }

    #[tokio::test]
    async fn fan_out_workflows_without_on_follow_the_trigger_settings() {
        let repo = tempfile::tempdir().unwrap();
        let commit = commit_files(
            repo.path(),
            &[(
                ".oore.yaml",
                Some(
                    "version: 2\ntargets:\n  android:\n    build: flutter build apk\nworkflows:\n  adhoc: {}\n  release:\n    on:\n      tag: v*\n",
                ),
            )],
        );
        let pool = local_pool(repo.path(), false).await;
        add_pipeline(&pool, "pl1", None, PUSH_TO_MAIN).await;
        assert_eq!(
            built(&pool, &commit, Revision::push("main")).await,
            ["pl1:adhoc"]
        );
        assert_eq!(
            built(&pool, &commit, Revision::tag("v2.0.0")).await,
            ["pl1:release"]
        );
    }

    #[tokio::test]
    async fn v1_and_missing_files_keep_the_trigger_settings() {
        let repo = tempfile::tempdir().unwrap();
        let commits = [
            commit_files(repo.path(), &[("README.md", Some("app"))]),
            commit_files(
                repo.path(),
                &[(".oore.yaml", Some("version: 1\nplatforms: [android]\n"))],
            ),
            commit_files(
                repo.path(),
                &[(
                    ".oore.yaml",
                    Some("version: 2\ntargets:\n  android:\n    build: flutter build apk\n"),
                )],
            ),
            commit_files(
                repo.path(),
                &[(".oore.yaml", Some("version: 2\nnope: 1\n"))],
            ),
        ];
        let pool = local_pool(repo.path(), false).await;
        add_pipeline(&pool, "pl1", None, PUSH_TO_MAIN).await;

        for commit in &commits {
            assert_eq!(built(&pool, commit, Revision::push("main")).await, ["pl1"]);
            assert!(
                built(&pool, commit, Revision::push("develop"))
                    .await
                    .is_empty()
            );
            assert!(
                built(&pool, commit, Revision::pr("main", Some("main")))
                    .await
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn an_explicit_config_path_is_read_for_its_on() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".oore")).unwrap();
        let commit = commit_files(
            repo.path(),
            &[(
                ".oore/release.yaml",
                Some(
                    "version: 2\ntargets:\n  android:\n    build: flutter build apk\non:\n  tag: v*\n",
                ),
            )],
        );
        let pool = local_pool(repo.path(), false).await;
        add_pipeline(&pool, "pl1", None, PUSH_TO_MAIN).await;
        exec(
            &pool,
            "UPDATE pipelines SET config_path = '.oore/release.yaml'",
        )
        .await;
        assert!(
            built(&pool, &commit, Revision::push("main"))
                .await
                .is_empty()
        );
        assert_eq!(built(&pool, &commit, Revision::tag("v3")).await, ["pl1"]);
    }

    #[tokio::test]
    async fn an_app_without_a_branch_builds_the_branch_of_its_repository() {
        let repo = tempfile::tempdir().unwrap();
        commit_files(repo.path(), &[(".oore.yaml", Some(V2_FILE))]);
        let pool = local_pool(repo.path(), false).await;
        add_pipeline(&pool, "pl1", Some("release"), "{}").await;
        let schedule = serde_json::from_str(r#"{"cron":"0 3 * * *"}"#).unwrap();
        let build = create_scheduled_build(&pool, &[0; 32], "pl1", &schedule)
            .await
            .unwrap();
        let branch: String = sqlx::query_scalar("SELECT branch FROM builds WHERE id = ?1")
            .bind(build)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(branch, "main");
    }

    /// A saved gate holds whatever the file says.
    #[tokio::test]
    async fn a_build_whose_file_does_not_resolve_keeps_the_saved_gates() {
        let signs = "version: 2\nworkflows:\n  release:\n    signing: { android: gone }\n    \
                     targets: { android: { build: ./build.sh } }\n";
        for (file, workflow) in [
            (signs, Some("release")),
            (signs, None),
            ("elsewhere.yaml", Some("release")),
            ("elsewhere.yaml", None),
        ] {
            let repo = tempfile::tempdir().unwrap();
            commit_files(repo.path(), &[(".oore.yaml", Some(file))]);
            let pool = local_pool(repo.path(), false).await;
            add_pipeline(&pool, "pl1", workflow, "{}").await;
            let schedule = serde_json::from_str(r#"{"cron":"0 3 * * *"}"#).unwrap();
            let gates = async || {
                let build = create_scheduled_build(&pool, &[0; 32], "pl1", &schedule)
                    .await
                    .unwrap();
                sqlx::query_as::<_, (bool, bool)>(
                    "SELECT approval_state IS 'pending', \
                            COALESCE(json_extract(config_snapshot, '$.publish_disabled'), 0) \
                     FROM builds WHERE id = ?1",
                )
                .bind(build)
                .fetch_one(&pool)
                .await
                .unwrap()
            };
            assert_eq!(gates().await, (false, false), "{file} {workflow:?}");
            exec(
                &pool,
                "INSERT INTO pipeline_workflow_settings \
                   (pipeline_id, workflow, approval_required, publish_enabled, updated_at) \
                 VALUES ('pl1', 'release', 1, 0, 0)",
            )
            .await;
            assert_eq!(gates().await, (true, true), "{file} {workflow:?}");
        }
    }
}
