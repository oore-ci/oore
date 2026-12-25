//! Submitting an App Store version for review at a set time, and the release
//! calendar that shows those times beside other dated release work.
//!
//! A schedule row is claimed (`scheduled` to `submitting`, compare and set)
//! before Apple is asked for anything, so concurrent passes submit once. The
//! submission itself is sent at most once per schedule: when its outcome is
//! unknown, because the daemon stopped or a call failed on the way, a later
//! pass reads App Store Connect and either records the submission or leaves
//! it to a person.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use oore_contract::{
    AppStoreDestination, AppStorePublishConfig, AppStoreReleaseType, Release, ReleaseCalendarEntry,
    ReleaseCalendarKind, ReleaseCalendarResponse, ReleaseState, ReleaseStore,
    ScheduleSubmissionRequest, SubmissionSchedule, SubmissionScheduleStatus,
};
use serde::Deserialize;
use sqlx::sqlite::SqliteRow;
use sqlx::{FromRow, Row, SqlitePool};
use tracing::{error, warn};
use uuid::Uuid;

use crate::AppState;
use crate::app_store_connect::AscError;
use crate::extractors::AuthUser;
use crate::project_rbac::{
    ProjectPermission, check_project_permission, person_project_role, require_project_permission,
};
use crate::releases::{
    self, ReleaseActor, ReleaseDeps, ReleaseError, StoreAction, StoreSubmission,
};
use crate::scheduler::ReleaseEventKind;
use crate::util::{ApiResult, bad_request, map_store_error as store_err, not_found, now_unix};

const MONITOR_INTERVAL: Duration = Duration::from_secs(20);
/// How late a submission may still go out. A daemon that was down for longer
/// leaves it to a person, who may no longer want it.
const MAX_LATE_SECS: i64 = 60 * 60;
/// A submission makes under ten calls of at most a minute each, so one
/// claimed for longer than this was interrupted.
const CLAIM_TIMEOUT_SECS: i64 = 15 * 60;
const MAX_AHEAD_SECS: i64 = 366 * 24 * 60 * 60;
const MAX_CALENDAR_SECS: i64 = 100 * 24 * 60 * 60;
const MAX_ERROR_CHARS: usize = 400;
const BATCH: i64 = 50;

/// Marks the claims of this daemon run.
static RUN_ID: LazyLock<String> = LazyLock::new(|| Uuid::new_v4().to_string());

/// Whether Oore can submit the release's version for review: it is prepared
/// and nobody submitted it, or App Review sent it back.
pub(crate) fn is_submittable(release: &Release) -> bool {
    release.store == ReleaseStore::AppStore
        && release.track == "app_store"
        && !releases::awaiting_approval(release)
        && match release.state {
            ReleaseState::Rejected => true,
            // Blocked also covers failing polls, so Apple's status decides.
            ReleaseState::Blocked => matches!(
                release.store_status.as_deref(),
                Some(
                    "PREPARE_FOR_SUBMISSION"
                        | "READY_FOR_REVIEW"
                        | "REJECTED"
                        | "METADATA_REJECTED"
                        | "DEVELOPER_REJECTED"
                        | "INVALID_BINARY"
                )
            ),
            _ => false,
        }
}

/// The schedule a release read carries (see `release_columns!`).
pub(crate) fn from_release_row(row: &SqliteRow) -> Result<Option<SubmissionSchedule>, String> {
    let Some(id) = row.get::<Option<String>, _>("submission_id") else {
        return Ok(None);
    };
    Ok(Some(SubmissionSchedule {
        id,
        submit_at: row.get("submission_at"),
        status: row.get::<String, _>("submission_status").parse()?,
        error: row.get("submission_error"),
        created_by_email: row.get("submission_by_email"),
    }))
}

// ── Choosing the time ───────────────────────────────────────────

/// Schedule the submission, or move the one that waits.
async fn set_schedule(
    pool: &SqlitePool,
    release: &Release,
    submit_at: i64,
    actor: &ReleaseActor,
    now: i64,
) -> Result<(), ReleaseError> {
    if submit_at <= now {
        return Err(ReleaseError::Invalid(
            "submit_at must be in the future".into(),
        ));
    }
    if submit_at > now + MAX_AHEAD_SECS {
        return Err(ReleaseError::Invalid(
            "submit_at must be at most a year ahead".into(),
        ));
    }
    if !is_submittable(release) {
        return Err(ReleaseError::Conflict(
            "Only an App Store version that is ready to submit or was rejected can be scheduled"
                .into(),
        ));
    }
    // One statement, so it cannot interleave with a claim: a claimed row
    // keeps its time, and the update then changes nothing.
    let saved = sqlx::query(
        "INSERT INTO submission_schedules \
             (id, release_id, submit_at, created_by, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?5) \
         ON CONFLICT (release_id) WHERE status IN ('scheduled', 'submitting') DO UPDATE \
         SET submit_at = excluded.submit_at, created_by = excluded.created_by, \
             updated_at = excluded.updated_at \
         WHERE status = 'scheduled'",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&release.id)
    .bind(submit_at)
    .bind(actor.user_id())
    .bind(now)
    .execute(pool)
    .await?;
    if saved.rows_affected() == 0 {
        return Err(ReleaseError::Conflict(
            "Oore is submitting this version now".into(),
        ));
    }
    releases::audit(
        pool,
        "release_submission_scheduled",
        &release.id,
        actor,
        serde_json::json!({ "actor_email": actor.email(), "submit_at": submit_at }),
    )
    .await;
    Ok(())
}

async fn cancel_schedule(
    pool: &SqlitePool,
    release_id: &str,
    actor: &ReleaseActor,
    now: i64,
) -> Result<(), ReleaseError> {
    let canceled = sqlx::query(
        "UPDATE submission_schedules SET status = 'canceled', updated_at = ?2 \
         WHERE release_id = ?1 AND status = 'scheduled'",
    )
    .bind(release_id)
    .bind(now)
    .execute(pool)
    .await?;
    if canceled.rows_affected() == 0 {
        return Err(ReleaseError::Conflict(
            "No submission is waiting: none is scheduled, or it already started".into(),
        ));
    }
    releases::audit(
        pool,
        "release_submission_canceled",
        release_id,
        actor,
        serde_json::json!({ "actor_email": actor.email() }),
    )
    .await;
    Ok(())
}

// ── Submitting on time ──────────────────────────────────────────

pub fn start_submission_monitor(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            if let Err(error) = run_tick(ReleaseDeps::from(&*state), now_unix()).await {
                error!(%error, "submission monitor: pass failed");
            }
            tokio::time::sleep(MONITOR_INTERVAL).await;
        }
    });
}

#[derive(FromRow)]
struct ScheduleRow {
    id: String,
    release_id: String,
    submit_at: i64,
    created_by: Option<String>,
    claimed_at: Option<i64>,
}

const SCHEDULE_SELECT: &str =
    "SELECT id, release_id, submit_at, created_by, claimed_at FROM submission_schedules";

/// One pass: settle interrupted submissions, drop schedules of versions that
/// moved on, then submit what is due.
async fn run_tick(deps: ReleaseDeps<'_>, now: i64) -> anyhow::Result<()> {
    let interrupted: Vec<ScheduleRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{SCHEDULE_SELECT} WHERE status = 'submitting' \
         AND (claimed_by IS NOT ?1 OR claimed_at < ?2) ORDER BY submit_at LIMIT ?3"
    )))
    .bind(RUN_ID.as_str())
    .bind(now - CLAIM_TIMEOUT_SECS)
    .bind(BATCH)
    .fetch_all(deps.pool)
    .await?;
    for row in interrupted {
        if let Err(error) = settle_interrupted(deps, &row, now).await {
            warn!(release_id = %row.release_id, ?error, "submission monitor: settling failed");
        }
    }

    // Someone submitted the version another way. Left waiting, the schedule
    // would resubmit it should App Review reject it before the time.
    sqlx::query(
        "UPDATE submission_schedules SET status = 'canceled', updated_at = ?1, \
         error = 'The version was no longer waiting to be submitted' \
         WHERE status = 'scheduled' AND release_id IN \
             (SELECT id FROM releases WHERE state NOT IN ('blocked', 'rejected'))",
    )
    .bind(now)
    .execute(deps.pool)
    .await?;

    let due: Vec<ScheduleRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{SCHEDULE_SELECT} WHERE status = 'scheduled' AND submit_at <= ?1 \
         ORDER BY submit_at LIMIT ?2"
    )))
    .bind(now)
    .bind(BATCH)
    .fetch_all(deps.pool)
    .await?;
    for row in due {
        if let Err(error) = submit_due(deps, &row, now).await {
            warn!(release_id = %row.release_id, ?error, "submission monitor: submission failed");
        }
    }
    Ok(())
}

/// Why a due schedule does not submit.
enum Refusal {
    /// Nothing was sent, and a later pass may get through.
    TryLater(String),
    Final(String),
}

async fn submit_due(
    deps: ReleaseDeps<'_>,
    row: &ScheduleRow,
    now: i64,
) -> Result<(), ReleaseError> {
    // The time is checked again: it may have moved since the row was read.
    let claimed = sqlx::query(
        "UPDATE submission_schedules SET status = 'submitting', claimed_by = ?2, \
         claimed_at = ?3, updated_at = ?3 \
         WHERE id = ?1 AND status = 'scheduled' AND submit_at <= ?3",
    )
    .bind(&row.id)
    .bind(RUN_ID.as_str())
    .bind(now)
    .execute(deps.pool)
    .await?;
    if claimed.rows_affected() == 0 {
        return Ok(());
    }

    let lock = releases::release_lock(&row.release_id);
    let _guard = lock.lock().await;
    let release = releases::load_release(deps.pool, &row.release_id).await?;
    match check_due(deps, row, &release, now).await? {
        Ok(StoreSubmission::Submitted) => {
            return finish_submitted(deps, row, &release, now).await;
        }
        Ok(_) => {}
        Err(Refusal::TryLater(message)) => {
            warn!(release_id = %release.id, %message, "scheduled submission waits for App Store Connect");
            sqlx::query(
                "UPDATE submission_schedules SET status = 'scheduled', claimed_by = NULL, \
                 claimed_at = NULL, updated_at = ?2 WHERE id = ?1 AND status = 'submitting'",
            )
            .bind(&row.id)
            .bind(now)
            .execute(deps.pool)
            .await?;
            return Ok(());
        }
        Err(Refusal::Final(message)) => {
            return finish_failed(deps, row, &release, &message, now).await;
        }
    }

    let Err(failure) = deps.store.act(&release, StoreAction::Resubmit).await else {
        return finish_submitted(deps, row, &release, now).await;
    };
    // The failed call may still have reached Apple, so its state decides, and
    // nothing is sent again.
    match deps.store.submission(&release).await {
        Ok(StoreSubmission::Submitted) => finish_submitted(deps, row, &release, now).await,
        Ok(_) => finish_failed(deps, row, &release, &format!("{failure:#}"), now).await,
        Err(error) => {
            warn!(release_id = %release.id, %error, "scheduled submission has an unknown outcome");
            // Given up here, so the next pass settles it.
            sqlx::query(
                "UPDATE submission_schedules SET claimed_by = NULL \
                 WHERE id = ?1 AND status = 'submitting'",
            )
            .bind(&row.id)
            .execute(deps.pool)
            .await?;
            Ok(())
        }
    }
}

/// Everything submitting by hand checks, once more at the chosen time, and
/// where Apple has the version.
async fn check_due(
    deps: ReleaseDeps<'_>,
    row: &ScheduleRow,
    release: &Release,
    now: i64,
) -> Result<Result<StoreSubmission, Refusal>, ReleaseError> {
    let refuse = |message: String| Ok(Err(Refusal::Final(message)));
    if now - row.submit_at > MAX_LATE_SECS {
        return refuse(
            "the time passed over an hour ago, while Oore was not running or could not reach App Store Connect"
                .into(),
        );
    }
    if !may_submit(deps.pool, row.created_by.as_deref(), &release.project_id).await? {
        return refuse(
            "the person who scheduled it may no longer manage this app's releases".into(),
        );
    }
    if let Some(freeze) =
        crate::release_freezes::active_freeze(deps.pool, &release.project_id).await?
    {
        return refuse(format!("releases are frozen: {}", freeze.reason));
    }
    if matches!(
        release.state,
        ReleaseState::InReview | ReleaseState::Approved
    ) {
        return Ok(Ok(StoreSubmission::Submitted));
    }
    if !is_submittable(release) {
        return refuse(format!("the release is {} now", release.state));
    }
    match deps.store.submission(release).await {
        Ok(StoreSubmission::Unavailable(message)) => refuse(message),
        Ok(found) => Ok(Ok(found)),
        Err(error) => {
            let message = format!("{error:#}");
            let passing = error
                .downcast_ref::<AscError>()
                .is_some_and(|error| !error.is_refusal());
            Ok(Err(if passing {
                Refusal::TryLater(message)
            } else {
                Refusal::Final(message)
            }))
        }
    }
}

/// Whether the person who chose the time may still submit.
async fn may_submit(
    pool: &SqlitePool,
    user_id: Option<&str>,
    project_id: &str,
) -> sqlx::Result<bool> {
    let Some(user_id) = user_id else {
        return Ok(false);
    };
    let role: Option<String> =
        sqlx::query_scalar("SELECT role FROM users WHERE id = ?1 AND status = 'active'")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    let Some(role) = role else {
        return Ok(false);
    };
    let role = person_project_role(pool, user_id, &role, project_id).await?;
    Ok(check_project_permission(
        &role,
        ProjectPermission::ManageReleases,
    ))
}

/// A submission whose outcome is unknown: record it when Apple has it, else
/// leave it to a person. It is never sent again.
async fn settle_interrupted(
    deps: ReleaseDeps<'_>,
    row: &ScheduleRow,
    now: i64,
) -> Result<(), ReleaseError> {
    let lock = releases::release_lock(&row.release_id);
    let _guard = lock.lock().await;
    let release = releases::load_release(deps.pool, &row.release_id).await?;
    let message = match deps.store.submission(&release).await {
        Ok(StoreSubmission::Submitted) => {
            return finish_submitted(deps, row, &release, now).await;
        }
        Ok(StoreSubmission::Ready) => {
            "it was interrupted, and App Store Connect does not show the version as submitted"
                .to_string()
        }
        Ok(StoreSubmission::Unavailable(message)) => format!("it was interrupted. {message}"),
        Err(error) if now - row.claimed_at.unwrap_or(0) <= MAX_LATE_SECS => {
            warn!(release_id = %release.id, %error, "interrupted submission could not be checked yet");
            return Ok(());
        }
        Err(error) => format!(
            "it was interrupted, and App Store Connect could not be read ({error:#}). Check there whether the version was submitted"
        ),
    };
    finish_failed(deps, row, &release, &message, now).await
}

/// Moves a claimed row to its end. False when another pass did it first.
async fn finish(
    pool: &SqlitePool,
    id: &str,
    status: SubmissionScheduleStatus,
    error: Option<&str>,
    now: i64,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE submission_schedules SET status = ?2, error = ?3, updated_at = ?4 \
         WHERE id = ?1 AND status = 'submitting'",
    )
    .bind(id)
    .bind(status.as_str())
    .bind(error)
    .bind(now)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

async fn finish_submitted(
    deps: ReleaseDeps<'_>,
    row: &ScheduleRow,
    release: &Release,
    now: i64,
) -> Result<(), ReleaseError> {
    if !finish(
        deps.pool,
        &row.id,
        SubmissionScheduleStatus::Submitted,
        None,
        now,
    )
    .await?
    {
        return Ok(());
    }
    // The release monitor records the review state it reads next.
    sqlx::query("UPDATE app_store_release_links SET next_poll_at = 0 WHERE release_id = ?1")
        .bind(&release.id)
        .execute(deps.pool)
        .await?;
    releases::note_rollout_hold(
        deps.pool,
        release,
        "Submitted for App Review as scheduled",
        now,
    )
    .await?;
    releases::audit(
        deps.pool,
        "release_submission_sent",
        &release.id,
        &ReleaseActor::System,
        serde_json::json!({ "submit_at": row.submit_at, "scheduled_by": row.created_by }),
    )
    .await;
    Ok(())
}

async fn finish_failed(
    deps: ReleaseDeps<'_>,
    row: &ScheduleRow,
    release: &Release,
    message: &str,
    now: i64,
) -> Result<(), ReleaseError> {
    let message: String = message.chars().take(MAX_ERROR_CHARS).collect();
    if !finish(
        deps.pool,
        &row.id,
        SubmissionScheduleStatus::Failed,
        Some(&message),
        now,
    )
    .await?
    {
        return Ok(());
    }
    let reason = format!("The scheduled submission for App Review did not go through: {message}");
    releases::note_rollout_hold(deps.pool, release, &reason, now).await?;
    releases::audit(
        deps.pool,
        "release_submission_failed",
        &release.id,
        &ReleaseActor::System,
        serde_json::json!({
            "submit_at": row.submit_at,
            "scheduled_by": row.created_by,
            "reason": message,
        }),
    )
    .await;
    releases::publish(
        deps.scheduler,
        release,
        ReleaseEventKind::Blocked,
        &ReleaseActor::System,
        Some(&reason),
    );
    Ok(())
}

// ── HTTP handlers ───────────────────────────────────────────────

/// `PUT /v1/releases/{release_id}/submission-schedule` — choose or move the
/// time the version is submitted for review.
pub async fn schedule_submission(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(release_id): Path<String>,
    Json(request): Json<ScheduleSubmissionRequest>,
) -> ApiResult<Release> {
    let (release, role) = releases::load_readable_release(&state, &auth, &release_id).await?;
    require_project_permission(&role, ProjectPermission::ManageReleases)?;
    set_schedule(
        &state.db,
        &release,
        request.submit_at,
        &releases::user_actor(&auth),
        now_unix(),
    )
    .await
    .map_err(ReleaseError::into_api)?;
    let mut release = releases::load_release(&state.db, &release_id)
        .await
        .map_err(ReleaseError::into_api)?;
    releases::set_allowed_actions(&role, &mut release);
    Ok(Json(release))
}

/// `DELETE /v1/releases/{release_id}/submission-schedule`
pub async fn cancel_submission(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(release_id): Path<String>,
) -> ApiResult<Release> {
    let (_, role) = releases::load_readable_release(&state, &auth, &release_id).await?;
    require_project_permission(&role, ProjectPermission::ManageReleases)?;
    cancel_schedule(
        &state.db,
        &release_id,
        &releases::user_actor(&auth),
        now_unix(),
    )
    .await
    .map_err(ReleaseError::into_api)?;
    let mut release = releases::load_release(&state.db, &release_id)
        .await
        .map_err(ReleaseError::into_api)?;
    releases::set_allowed_actions(&role, &mut release);
    Ok(Json(release))
}

#[derive(Deserialize)]
pub struct CalendarQuery {
    from: i64,
    to: i64,
    project_id: Option<String>,
}

/// `GET /v1/release-calendar` — dated release work in the caller's apps.
pub async fn get_release_calendar(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(query): Query<CalendarQuery>,
) -> ApiResult<ReleaseCalendarResponse> {
    if query.to <= query.from || query.to.saturating_sub(query.from) > MAX_CALENDAR_SECS {
        return Err(bad_request(
            "invalid_input",
            "to must be after from, by at most 100 days",
        ));
    }
    if let Some(project_id) = &query.project_id {
        let role = releases::project_role(&state, &auth, project_id).await?;
        require_project_permission(&role, ProjectPermission::Read)
            .map_err(|_| not_found("not_found", "Project not found"))?;
    }
    let every_app = auth.0.role == "owner" || auth.0.role == "admin";
    let mut entries = calendar_entries(
        &state.db,
        (!every_app).then_some(auth.0.user_id.as_str()),
        &query,
    )
    .await
    .map_err(store_err("Failed to load the release calendar"))?;
    entries.retain(|entry| crate::session::current_allows_project(&entry.project_id));
    Ok(Json(ReleaseCalendarResponse { entries }))
}

/// The dated entries in the range, of the apps `member` belongs to, or of
/// every app without one.
async fn calendar_entries(
    pool: &SqlitePool,
    member: Option<&str>,
    query: &CalendarQuery,
) -> anyhow::Result<Vec<ReleaseCalendarEntry>> {
    let rows = sqlx::query(
        "WITH visible AS ( \
             SELECT r.id, r.project_id, p.name AS project_name, r.store, r.track, \
                    r.version_name, r.state, r.next_step_at, r.auto_rollout \
             FROM releases r JOIN projects p ON p.id = r.project_id \
             WHERE (?3 IS NULL OR EXISTS (SELECT 1 FROM project_members pm \
                       WHERE pm.project_id = r.project_id AND pm.user_id = ?3)) \
               AND (?4 IS NULL OR r.project_id = ?4)) \
         SELECT v.*, 'submission' AS kind, s.submit_at AS at, s.status AS submission_status, \
                NULL AS config \
         FROM submission_schedules s JOIN visible v ON v.id = s.release_id \
         WHERE s.status <> 'canceled' AND s.submit_at >= ?1 AND s.submit_at < ?2 \
         UNION ALL \
         SELECT v.*, 'store_release', 0, NULL, l.config \
         FROM app_store_release_links l JOIN visible v ON v.id = l.release_id \
         WHERE v.track = 'app_store' \
           AND v.state IN ('processing', 'blocked', 'in_review', 'approved') \
         UNION ALL \
         SELECT v.*, 'rollout_step', v.next_step_at, NULL, NULL FROM visible v \
         WHERE v.state = 'rolling' AND v.auto_rollout <> 0 \
           AND v.next_step_at >= ?1 AND v.next_step_at < ?2 \
         UNION ALL \
         SELECT v.*, 'live', live.at, NULL, NULL FROM visible v \
         JOIN (SELECT release_id, MIN(at) AS at FROM release_history \
               WHERE to_state IN ('rolling', 'complete') GROUP BY release_id) live \
           ON live.release_id = v.id \
         WHERE v.track IN ('app_store', 'production') AND live.at >= ?1 AND live.at < ?2",
    )
    .bind(query.from)
    .bind(query.to)
    .bind(member)
    .bind(&query.project_id)
    .fetch_all(pool)
    .await?;
    let parsed = |message: String| anyhow::anyhow!(message);
    let mut entries = Vec::with_capacity(rows.len());
    for row in &rows {
        let kind = match row.get::<String, _>("kind").as_str() {
            "submission" => ReleaseCalendarKind::Submission,
            "store_release" => ReleaseCalendarKind::StoreRelease,
            "rollout_step" => ReleaseCalendarKind::RolloutStep,
            _ => ReleaseCalendarKind::Live,
        };
        let at = if kind == ReleaseCalendarKind::StoreRelease {
            let config = row.get::<Option<String>, _>("config").unwrap_or_default();
            match store_release_at(&config) {
                Some(at) if (query.from..query.to).contains(&at) => at,
                _ => continue,
            }
        } else {
            row.get("at")
        };
        entries.push(ReleaseCalendarEntry {
            kind,
            at,
            project_id: row.get("project_id"),
            project_name: row.get("project_name"),
            release_id: row.get("id"),
            store: row.get::<String, _>("store").parse().map_err(parsed)?,
            track: row.get("track"),
            version_name: row.get("version_name"),
            release_state: row.get::<String, _>("state").parse().map_err(parsed)?,
            submission_status: row
                .get::<Option<String>, _>("submission_status")
                .map(|status| status.parse().map_err(parsed))
                .transpose()?,
        });
    }
    entries.sort_by(|a, b| (a.at, &a.release_id).cmp(&(b.at, &b.release_id)));
    Ok(entries)
}

/// The date Apple releases the version on, when its release type is
/// scheduled.
fn store_release_at(config: &str) -> Option<i64> {
    let config: AppStorePublishConfig = serde_json::from_str(config).ok()?;
    if config.destination != AppStoreDestination::AppStore
        || config.release_type != AppStoreReleaseType::Scheduled
    {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(&config.earliest_release_date?)
        .ok()
        .map(|at| at.timestamp())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::releases::{BoxFuture, NewRelease, ReleaseStoreClient, StoreChange};
    use crate::scheduler::Scheduler;

    const NOW: i64 = 1_000_000;
    const AT: i64 = NOW + 600;

    /// App Store Connect as far as a submission sees it.
    struct FakeApple {
        found: Mutex<StoreSubmission>,
        submits: Mutex<usize>,
        /// Errors the next reads answer with.
        read_errors: Mutex<Vec<AscError>>,
        /// The next submit fails, after Apple took it when `true`.
        submit_fails: Mutex<Option<bool>>,
        /// Signals `entered`, then holds the submit until notified.
        gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
        entered: tokio::sync::Notify,
    }

    impl ReleaseStoreClient for FakeApple {
        fn apply<'a>(
            &'a self,
            _: &'a Release,
            _: StoreChange,
        ) -> BoxFuture<'a, anyhow::Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn crash_rate<'a>(&'a self, _: &'a Release) -> BoxFuture<'a, anyhow::Result<Option<f64>>> {
            Box::pin(async { Ok(None) })
        }

        fn submission<'a>(
            &'a self,
            _: &'a Release,
        ) -> BoxFuture<'a, anyhow::Result<StoreSubmission>> {
            Box::pin(async {
                if let Some(error) = self.read_errors.lock().unwrap().pop() {
                    return Err(error.into());
                }
                Ok(self.found.lock().unwrap().clone())
            })
        }

        fn act<'a>(
            &'a self,
            _: &'a Release,
            action: StoreAction,
        ) -> BoxFuture<'a, anyhow::Result<()>> {
            assert_eq!(action, StoreAction::Resubmit);
            Box::pin(async {
                let gate = self.gate.lock().unwrap().take();
                if let Some(gate) = gate {
                    self.entered.notify_one();
                    gate.notified().await;
                }
                *self.submits.lock().unwrap() += 1;
                let fails = self.submit_fails.lock().unwrap().take();
                if fails != Some(false) {
                    *self.found.lock().unwrap() = StoreSubmission::Submitted;
                }
                match fails {
                    Some(_) => Err(AscError::new("Review submission timed out").into()),
                    None => Ok(()),
                }
            })
        }
    }

    struct Ctx {
        pool: SqlitePool,
        scheduler: Arc<Scheduler>,
        apple: FakeApple,
        release_id: String,
    }

    impl Ctx {
        async fn new() -> Self {
            let pool = releases::tests::pool().await;
            sqlx::raw_sql(
                "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
                 VALUES ('m1', 'p1', 'u1', 'maintainer', 'u1', 0, 0)",
            )
            .execute(&pool)
            .await
            .unwrap();
            let mut ctx = Self {
                pool,
                scheduler: Scheduler::new(16),
                apple: FakeApple {
                    found: Mutex::new(StoreSubmission::Ready),
                    submits: Mutex::default(),
                    read_errors: Mutex::default(),
                    submit_fails: Mutex::default(),
                    gate: Mutex::default(),
                    entered: tokio::sync::Notify::new(),
                },
                release_id: String::new(),
            };
            let release = releases::create_release(
                ctx.deps(),
                NewRelease {
                    store: ReleaseStore::AppStore,
                    state: ReleaseState::Blocked,
                    rollout_fraction: 0.0,
                    ..releases::tests::new_release("app_store", Default::default())
                },
                &ReleaseActor::System,
                None,
            )
            .await
            .unwrap();
            ctx.release_id = release.id;
            sqlx::query(
                "INSERT INTO app_store_release_links (release_id, pipeline_id, bundle_id, version, \
                 build_number, config, stage, store_status, next_poll_at, created_at, updated_at) \
                 VALUES (?1, 'pl1', 'com.example.app', '1.2.0', '120', '{}', 'review', \
                 'PREPARE_FOR_SUBMISSION', 5, 0, 0)",
            )
            .bind(&ctx.release_id)
            .execute(&ctx.pool)
            .await
            .unwrap();
            ctx
        }

        /// With a submission scheduled at `AT`.
        async fn scheduled() -> Self {
            let ctx = Self::new().await;
            ctx.schedule(AT).await.unwrap();
            ctx
        }

        fn deps(&self) -> ReleaseDeps<'_> {
            ReleaseDeps {
                pool: &self.pool,
                scheduler: &self.scheduler,
                store: &self.apple,
            }
        }

        async fn load(&self) -> Release {
            releases::load_release(&self.pool, &self.release_id)
                .await
                .unwrap()
        }

        async fn schedule(&self, at: i64) -> Result<(), ReleaseError> {
            set_schedule(&self.pool, &self.load().await, at, &user(), NOW).await
        }

        async fn cancel(&self) -> Result<(), ReleaseError> {
            cancel_schedule(&self.pool, &self.release_id, &user(), NOW).await
        }

        async fn tick(&self, now: i64) {
            run_tick(self.deps(), now).await.unwrap();
        }

        fn submits(&self) -> usize {
            *self.apple.submits.lock().unwrap()
        }

        async fn status(&self) -> (String, Option<String>) {
            sqlx::query_as("SELECT status, error FROM submission_schedules ORDER BY rowid DESC")
                .fetch_one(&self.pool)
                .await
                .unwrap()
        }

        async fn sql(&self, sql: &'static str) {
            sqlx::raw_sql(sql).execute(&self.pool).await.unwrap();
        }

        /// The schedule failed for `why`, someone was told once, and nothing
        /// more is sent later.
        async fn assert_failed(
            &self,
            events: &mut tokio::sync::broadcast::Receiver<crate::scheduler::ReleaseEvent>,
            why: &str,
            submits: usize,
        ) {
            let (status, error) = self.status().await;
            assert_eq!(status, "failed");
            assert!(error.as_deref().unwrap().contains(why), "{error:?}");
            let event = events.try_recv().unwrap();
            assert_eq!(event.kind, ReleaseEventKind::Blocked);
            assert!(event.reason.unwrap().contains(why));
            self.tick(AT + 60).await;
            assert!(events.try_recv().is_err());
            assert_eq!(self.submits(), submits);
        }
    }

    fn user() -> ReleaseActor {
        ReleaseActor::User {
            user_id: "u1".into(),
            email: "dev@example.com".into(),
        }
    }

    #[tokio::test]
    async fn submits_once_when_due() {
        let ctx = Ctx::scheduled().await;
        let shown = ctx.load().await.submission_schedule.unwrap();
        assert_eq!(shown.submit_at, AT);
        assert_eq!(shown.created_by_email.as_deref(), Some("dev@example.com"));
        ctx.tick(AT - 1).await;
        assert_eq!(ctx.submits(), 0);
        ctx.tick(AT).await;
        ctx.tick(AT + 60).await;
        assert_eq!(ctx.submits(), 1);
        assert_eq!(ctx.status().await.0, "submitted");
        let next_poll: i64 = sqlx::query_scalar("SELECT next_poll_at FROM app_store_release_links")
            .fetch_one(&ctx.pool)
            .await
            .unwrap();
        assert_eq!(next_poll, 0);
    }

    #[tokio::test]
    async fn concurrent_passes_submit_once() {
        let ctx = Ctx::scheduled().await;
        tokio::join!(ctx.tick(AT), ctx.tick(AT), ctx.tick(AT), ctx.tick(AT));
        assert_eq!(ctx.submits(), 1);
        assert_eq!(ctx.status().await.0, "submitted");
    }

    #[tokio::test]
    async fn a_submission_the_last_run_left_open_is_settled_from_apple_and_not_sent_again() {
        for (found, status) in [
            (StoreSubmission::Submitted, "submitted"),
            (StoreSubmission::Ready, "failed"),
        ] {
            let ctx = Ctx::scheduled().await;
            let mut events = ctx.scheduler.subscribe_release_events();
            sqlx::query(
                "UPDATE submission_schedules SET status = 'submitting', claimed_by = 'last run', \
                 claimed_at = ?1",
            )
            .bind(AT)
            .execute(&ctx.pool)
            .await
            .unwrap();
            *ctx.apple.found.lock().unwrap() = found;
            // Apple cannot be read at first.
            ctx.apple
                .read_errors
                .lock()
                .unwrap()
                .push(AscError::new("503"));
            ctx.tick(AT + 5).await;
            assert_eq!(ctx.status().await.0, "submitting");
            ctx.tick(AT + 25).await;
            assert_eq!(ctx.status().await.0, status);
            assert_eq!(ctx.submits(), 0);
            assert_eq!(events.try_recv().is_ok(), status == "failed");
        }
    }

    #[tokio::test]
    async fn a_submit_that_fails_is_never_repeated() {
        // Apple took it, though the call failed.
        let ctx = Ctx::scheduled().await;
        *ctx.apple.submit_fails.lock().unwrap() = Some(true);
        ctx.tick(AT).await;
        assert_eq!(ctx.status().await.0, "submitted");
        assert_eq!(ctx.submits(), 1);

        // Apple did not.
        let ctx = Ctx::scheduled().await;
        let mut events = ctx.scheduler.subscribe_release_events();
        *ctx.apple.submit_fails.lock().unwrap() = Some(false);
        ctx.tick(AT).await;
        ctx.assert_failed(&mut events, "timed out", 1).await;
        let shown = ctx.load().await.submission_schedule.unwrap();
        assert_eq!(shown.status, SubmissionScheduleStatus::Failed);
        // A person may choose a new time.
        ctx.schedule(AT + 600).await.unwrap();
        assert_eq!(ctx.status().await.0, "scheduled");
    }

    #[tokio::test]
    async fn a_passing_read_failure_tries_again_and_a_refusal_does_not() {
        let ctx = Ctx::scheduled().await;
        ctx.apple
            .read_errors
            .lock()
            .unwrap()
            .push(AscError::new("503"));
        ctx.tick(AT).await;
        assert_eq!(
            (ctx.status().await.0.as_str(), ctx.submits()),
            ("scheduled", 0)
        );
        ctx.tick(AT + 20).await;
        assert_eq!(
            (ctx.status().await.0.as_str(), ctx.submits()),
            ("submitted", 1)
        );

        let ctx = Ctx::scheduled().await;
        let mut events = ctx.scheduler.subscribe_release_events();
        ctx.apple
            .read_errors
            .lock()
            .unwrap()
            .push(AscError::refused("key revoked"));
        ctx.tick(AT).await;
        ctx.assert_failed(&mut events, "key revoked", 0).await;
    }

    #[tokio::test]
    async fn canceled_or_moved_submissions_do_not_go_out_at_the_old_time() {
        let ctx = Ctx::scheduled().await;
        ctx.schedule(AT + 600).await.unwrap();
        ctx.tick(AT).await;
        assert_eq!(ctx.submits(), 0);
        ctx.cancel().await.unwrap();
        ctx.tick(AT + 600).await;
        assert_eq!(ctx.submits(), 0);
        assert_eq!(ctx.status().await.0, "canceled");
        assert!(ctx.load().await.submission_schedule.is_none());
        assert!(matches!(ctx.cancel().await, Err(ReleaseError::Conflict(_))));
    }

    #[tokio::test]
    async fn cancel_and_move_lose_to_a_submission_that_started() {
        let ctx = Ctx::scheduled().await;
        let gate = Arc::new(tokio::sync::Notify::new());
        *ctx.apple.gate.lock().unwrap() = Some(gate.clone());
        tokio::join!(ctx.tick(AT), async {
            ctx.apple.entered.notified().await;
            assert!(matches!(ctx.cancel().await, Err(ReleaseError::Conflict(_))));
            assert!(matches!(
                ctx.schedule(AT + 600).await,
                Err(ReleaseError::Conflict(_))
            ));
            gate.notify_one();
        });
        assert_eq!(ctx.status().await.0, "submitted");
        assert_eq!(ctx.submits(), 1);
    }

    #[tokio::test]
    async fn what_submitting_by_hand_checks_is_checked_again_at_the_time() {
        for (change, why) in [
            (
                "INSERT INTO release_freezes (id, project_id, scope, reason, created_at) \
                 VALUES ('f1', 'p1', 'p1', 'Sale weekend', 1)",
                "Sale weekend",
            ),
            (
                "UPDATE project_members SET role = 'developer'",
                "no longer manage",
            ),
            ("UPDATE users SET status = 'disabled'", "no longer manage"),
            (
                "UPDATE app_store_release_links SET store_status = 'PENDING_CONTRACT'",
                "blocked now",
            ),
        ] {
            let ctx = Ctx::scheduled().await;
            let mut events = ctx.scheduler.subscribe_release_events();
            ctx.sql(change).await;
            ctx.tick(AT).await;
            ctx.assert_failed(&mut events, why, 0).await;
        }
        let ctx = Ctx::scheduled().await;
        let mut events = ctx.scheduler.subscribe_release_events();
        *ctx.apple.found.lock().unwrap() = StoreSubmission::Unavailable("Another build".into());
        ctx.tick(AT).await;
        ctx.assert_failed(&mut events, "Another build", 0).await;
    }

    #[tokio::test]
    async fn a_daemon_that_was_down_submits_up_to_an_hour_late() {
        let ctx = Ctx::scheduled().await;
        ctx.tick(AT + MAX_LATE_SECS).await;
        assert_eq!(ctx.submits(), 1);

        let ctx = Ctx::scheduled().await;
        let mut events = ctx.scheduler.subscribe_release_events();
        ctx.tick(AT + MAX_LATE_SECS + 1).await;
        ctx.assert_failed(&mut events, "over an hour ago", 0).await;
    }

    #[tokio::test]
    async fn a_version_submitted_another_way_drops_its_schedule() {
        let ctx = Ctx::scheduled().await;
        ctx.sql("UPDATE releases SET state = 'in_review'").await;
        ctx.tick(NOW + 60).await;
        assert_eq!(ctx.status().await.0, "canceled");
        // Rejected before the time: it must not go back on its own.
        ctx.sql("UPDATE releases SET state = 'rejected'").await;
        ctx.tick(AT).await;
        assert_eq!(ctx.submits(), 0);
    }

    #[tokio::test]
    async fn a_deleted_app_takes_its_schedule_along() {
        let ctx = Ctx::scheduled().await;
        ctx.sql("DELETE FROM releases; DELETE FROM builds; DELETE FROM projects")
            .await;
        ctx.tick(AT).await;
        assert_eq!(ctx.submits(), 0);
    }

    #[tokio::test]
    async fn refuses_past_times_and_versions_that_cannot_be_submitted() {
        let ctx = Ctx::new().await;
        for at in [NOW - 1, NOW, NOW + MAX_AHEAD_SECS + 1] {
            assert!(matches!(
                ctx.schedule(at).await,
                Err(ReleaseError::Invalid(_))
            ));
        }
        ctx.sql("UPDATE releases SET state = 'in_review'").await;
        assert!(matches!(
            ctx.schedule(AT).await,
            Err(ReleaseError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn the_calendar_shows_dated_work_of_the_callers_apps() {
        let ctx = Ctx::scheduled().await;
        sqlx::query("UPDATE app_store_release_links SET config = ?1")
            .bind(
                serde_json::to_string(&AppStorePublishConfig {
                    destination: AppStoreDestination::AppStore,
                    release_type: AppStoreReleaseType::Scheduled,
                    earliest_release_date: Some("1970-01-13T00:00:00Z".into()),
                    ..Default::default()
                })
                .unwrap(),
            )
            .execute(&ctx.pool)
            .await
            .unwrap();
        let play = releases::create_release(
            ctx.deps(),
            releases::tests::new_release("production", Default::default()),
            &user(),
            None,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE release_history SET at = ?1 WHERE release_id = ?2")
            .bind(NOW - 100)
            .bind(&play.id)
            .execute(&ctx.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE releases SET next_step_at = ?1 WHERE id = ?2")
            .bind(NOW + 100)
            .bind(&play.id)
            .execute(&ctx.pool)
            .await
            .unwrap();
        let query = |from, to| CalendarQuery {
            from,
            to,
            project_id: None,
        };
        let kinds = |entries: Vec<ReleaseCalendarEntry>| {
            entries
                .into_iter()
                .map(|entry| (entry.kind, entry.at))
                .collect::<Vec<_>>()
        };
        use ReleaseCalendarKind::{Live, RolloutStep, StoreRelease, Submission};
        let all = calendar_entries(&ctx.pool, Some("u1"), &query(0, 2 * NOW))
            .await
            .unwrap();
        assert_eq!(
            kinds(all),
            [
                (Live, NOW - 100),
                (RolloutStep, NOW + 100),
                (Submission, AT),
                (StoreRelease, 12 * 86_400),
            ]
        );
        // The end is exclusive.
        let some = calendar_entries(&ctx.pool, None, &query(NOW, AT))
            .await
            .unwrap();
        assert_eq!(kinds(some), [(RolloutStep, NOW + 100)]);
        let stranger = calendar_entries(&ctx.pool, Some("u9"), &query(0, 2 * NOW))
            .await
            .unwrap();
        assert!(stranger.is_empty());
    }
}
