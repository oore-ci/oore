//! Store health for the Home dashboard: Google Play crash and ANR rates with
//! their top issues, and App Store hang rate and launch time.
//!
//! The daemon discovers apps from releases and from pipelines' Google Play
//! settings, reads each store in the background with that pipeline's
//! publishing credentials, and keeps
//! the latest result so Home never waits on a store. Only the monitor reads
//! stores; a manual refresh marks rows due and wakes it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use axum::Json;
use axum::extract::State;
use oore_contract::{
    RefreshStoreVitalsRequest, ReleaseStore, StoreAppVersion, StoreAppVitals, StoreErrorIssue,
    StoreProblem, StoreReadStatus, StoreVersionVitals, StoreVital, StoreVitalKind, StoreVitalPoint,
    StoreVitalsRefresh, StoreVitalsResponse,
};
use oore_google_play::{
    Pace, PlayApiError, PlayErrorIssue, PlayVersionRate, PlayVitalsDay, PlayVitalsKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, QueryBuilder, Sqlite, SqlitePool};
use tokio::sync::{Notify, broadcast};
use tokio::task::{Id, JoinSet};
use tracing::{error, warn};

use crate::AppState;
use crate::app_store_connect::{AppStoreConnect, AscApi, AscError};
use crate::extractors::AuthUser;
use crate::google_tokens;
use crate::store_sync::{check_rate_limit, note_rate_limit};
use crate::util::{ApiFailure, ApiResult, internal_err, map_store_error, now_unix};

const MONITOR_INTERVAL: Duration = Duration::from_secs(5 * 60);
const REFRESH_AFTER_SECS: i64 = 6 * 60 * 60;
/// A failed read is often a setting someone is fixing right now.
const RETRY_AFTER_SECS: i64 = 15 * 60;
/// Rows read this recently are not read again on a manual refresh.
const MANUAL_REFRESH_COOLDOWN_SECS: i64 = 30;
const MANUAL_REFRESH_LIMIT: i64 = 20;
/// How long a manual refresh waits for the monitor before answering with
/// whatever has been read so far. Keep it well under proxy timeouts.
const MANUAL_REFRESH_WAIT: Duration = Duration::from_secs(20);
/// A claimed row is read again after this if its read never finished, for
/// example because the daemon stopped mid-read.
const CLAIM_SECS: i64 = RETRY_AFTER_SECS;

/// Wakes the monitor for rows that a person or a changed account made due.
static MONITOR_WAKE: Notify = Notify::const_new();
/// Tells waiting refreshes about each row the monitor has read.
static READ_DONE: LazyLock<broadcast::Sender<FinishedRead>> =
    LazyLock::new(|| broadcast::channel(256).0);
/// Apps read from the stores at once, as in the store sync.
const APPS_AT_ONCE: usize = 8;
/// How long one app may take, waiting for its turns included, so that a store
/// that hangs for it does not keep its place from the others.
const APP_READ_LIMIT: Duration = Duration::from_secs(60);
/// Google allows 10 Reporting API calls a second
/// (<https://developers.google.com/play/developer/reporting/limits>), and an
/// app takes seven. Pairs spread over the second stay under that even when
/// some calls arrive later than others.
const REPORTING_CALLS: (usize, Duration) = (2, Duration::from_millis(250));
/// Apple documents an hourly limit per API key, about 3,500
/// (<https://developer.apple.com/documentation/appstoreconnectapi/identifying-rate-limits>);
/// developers also report a 429 past some 300 calls a minute. An app takes one
/// call, or two the first time.
const APP_STORE_CALLS: (usize, Duration) = (60, Duration::from_secs(15));
const TOP_ISSUES: u32 = 5;
/// Days of daily points and between the two 28-day rates compared.
const PLAY_PERIOD_DAYS: i64 = 28;
const MAX_VERSIONS: usize = 20;
/// Google Play's bad-behavior thresholds for user-perceived rates.
const PLAY_CRASH_THRESHOLD: f64 = 0.0109;
const PLAY_ANR_THRESHOLD: f64 = 0.0047;

/// A store entry: project, store and app identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, FromRow)]
struct AppKey {
    project_id: String,
    store: String,
    app_identifier: String,
}

#[derive(Debug, Clone)]
struct FinishedRead {
    app: AppKey,
    started: i64,
    failed: bool,
    /// A refresh was asked for while it ran, so its app is read again.
    again: bool,
}

/// A vital as `vitals_json` keeps it. The app's versions travel with the
/// crash rate, so rows written before versions existed still read.
#[derive(Debug, Serialize, Deserialize)]
struct StoredVital {
    #[serde(flatten)]
    vital: StoreVital,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    versions: Option<Vec<StoreVersionVitals>>,
}

/// A failed read, explained for people. It reads as the error it holds.
#[derive(Debug)]
struct Explained {
    problem: StoreProblem,
    error: anyhow::Error,
}

impl std::fmt::Display for Explained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl std::error::Error for Explained {}

/// The store's name for people.
fn store_name(store: &str) -> &'static str {
    match store {
        "google_play" => "Google Play",
        _ => "App Store Connect",
    }
}

/// Whether a row is being read or is next in line because someone asked.
/// `next_refresh_at` is 0 only for those and for new rows.
fn is_reading(next_refresh_at: i64, reading_since: Option<i64>, now: i64) -> bool {
    next_refresh_at == 0 || reading_since.is_some_and(|since| since > now - CLAIM_SECS)
}

#[derive(Debug, FromRow)]
struct StatusRow {
    next_refresh_at: i64,
    reading_since: Option<i64>,
    checked_at: Option<i64>,
    problem: Option<String>,
}

impl StatusRow {
    fn status(&self, now: i64) -> StoreReadStatus {
        crate::store_problem::status(
            is_reading(self.next_refresh_at, self.reading_since, now),
            self.checked_at,
            self.problem.as_deref(),
        )
    }
}

/// How the reads of one of an app's stores stand, over all of its packages.
pub(crate) async fn store_status(
    pool: &SqlitePool,
    project_id: &str,
    store: &str,
) -> sqlx::Result<StoreReadStatus> {
    let rows: Vec<StatusRow> = sqlx::query_as(
        "SELECT next_refresh_at, reading_since, checked_at, \
           COALESCE(problem, sync_problem) AS problem \
         FROM store_app_vitals WHERE project_id = ?1 AND store = ?2 ORDER BY app_identifier",
    )
    .bind(project_id)
    .bind(store)
    .fetch_all(pool)
    .await?;
    let now = now_unix();
    Ok(rows
        .iter()
        .map(|row| row.status(now))
        .fold(StoreReadStatus::default(), |all, one| StoreReadStatus {
            reading: all.reading || one.reading,
            checked_at: all.checked_at.max(one.checked_at),
            problem: all.problem.or(one.problem),
        }))
}

/// Forgets what the stores said about an app's old account and reads them
/// again now, Crashlytics included. Without a project, everything that
/// failed is tried again: a key several apps share was changed.
pub(crate) async fn account_changed(
    state: &AppState,
    project_id: Option<&str>,
) -> sqlx::Result<()> {
    discover_apps(&state.db).await?;
    let mut changed: Vec<String> = sqlx::query_scalar(
        "UPDATE store_app_vitals \
         SET error = NULL, problem = NULL, sync_problem = NULL, next_refresh_at = 0 \
         WHERE project_id = ?1 OR (?1 IS NULL AND COALESCE(problem, sync_problem) IS NOT NULL) \
         RETURNING project_id",
    )
    .bind(project_id)
    .fetch_all(&state.db)
    .await?;
    changed.extend(
        sqlx::query_scalar::<_, String>(
            "UPDATE firebase_apps SET error = NULL, problem = NULL, next_read_at = 0 \
             WHERE project_id = ?1 OR (?1 IS NULL AND problem IS NOT NULL) RETURNING project_id",
        )
        .bind(project_id)
        .fetch_all(&state.db)
        .await?,
    );
    changed.extend(project_id.map(str::to_string));
    changed.sort();
    changed.dedup();
    for project_id in &changed {
        state.events.store_changed(project_id, true);
    }
    MONITOR_WAKE.notify_one();
    crate::version_use::wake();
    Ok(())
}

#[derive(Debug, FromRow)]
struct VitalsRow {
    #[sqlx(flatten)]
    read: StatusRow,
    project_id: String,
    project_name: String,
    store: String,
    app_identifier: String,
    vitals_json: Option<String>,
    issues_json: Option<String>,
    installs_json: Option<String>,
    error: Option<String>,
    refreshed_at: Option<i64>,
}

/// `GET /v1/store-vitals`
pub async fn get_store_vitals(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<StoreVitalsResponse> {
    load_vitals(&state, &auth).await.map(Json)
}

/// `POST /v1/store-vitals/refresh` — read the stores now for the caller's
/// apps, or one of them, for example right after fixing a permission, instead
/// of waiting for the next scheduled read.
pub async fn refresh_store_vitals(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    body: Option<Json<RefreshStoreVitalsRequest>>,
) -> ApiResult<StoreVitalsResponse> {
    let request = body.map(|Json(request)| request).unwrap_or_default();
    let wait = request.wait.unwrap_or(true);
    let project_id = request.project_id;
    if let Some(project_id) = &project_id {
        crate::project_rbac::require_project_access(
            &state.db,
            &auth.0,
            project_id,
            crate::project_rbac::ProjectPermission::Read,
        )
        .await?;
    }
    let store_err = |e: sqlx::Error| {
        error!(error = %e, "failed to refresh store vitals");
        internal_err("store_error", "Failed to refresh store vitals")
    };
    let privileged = auth.0.role == "owner" || auth.0.role == "admin";
    let scope = RefreshScope {
        member_user_id: (!privileged).then_some(auth.0.user_id.as_str()),
        project_id: project_id.as_deref(),
    };
    // Listen before marking, so no read is missed.
    let mut reads = READ_DONE.subscribe();
    let now = now_unix();
    // Someone who does not wait may ask for every app: the monitor paces them.
    let limit = if wait { MANUAL_REFRESH_LIMIT } else { -1 };
    let marked = mark_due(&state.db, &scope, now, limit)
        .await
        .map_err(store_err)?;
    let mut refresh = marked.progress;
    let crash_reads = mark_crash_reads_due(&state.db, &scope)
        .await
        .map_err(store_err)?;
    for project_id in marked
        .apps
        .iter()
        .map(|app| &app.project_id)
        .chain(&crash_reads)
        .collect::<HashSet<_>>()
    {
        state.events.store_changed(project_id, true);
    }
    if !crash_reads.is_empty() {
        crate::version_use::wake();
    }
    if !marked.apps.is_empty() {
        MONITOR_WAKE.notify_one();
    }
    if wait && !marked.apps.is_empty() {
        // A slow store must not hold the request open; whatever is still
        // being read shows up on a later load.
        let _ = tokio::time::timeout(
            MANUAL_REFRESH_WAIT,
            count_reads(&mut reads, marked.apps, now, &mut refresh),
        )
        .await;
    }
    let mut response = load_vitals(&state, &auth).await?;
    response.refresh = Some(refresh);
    if !wait {
        crate::store_sync::sync_soon(state, auth, project_id);
    }
    Ok(Json(response))
}

/// Count reads of `apps` that began at or after `since`, until each is read.
/// An earlier read says nothing about what was just fixed; its row stays due
/// and is read again. That also tells one that began in the same second.
async fn count_reads(
    reads: &mut broadcast::Receiver<FinishedRead>,
    mut apps: HashSet<AppKey>,
    since: i64,
    refresh: &mut StoreVitalsRefresh,
) {
    while !apps.is_empty() {
        match reads.recv().await {
            Ok(read) if read.started >= since && !read.again && apps.remove(&read.app) => {
                refresh.read += 1;
                refresh.waiting -= 1;
                refresh.failed += i64::from(read.failed);
            }
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// The apps a refresh is for.
struct RefreshScope<'a> {
    /// Only this user's apps; owners and admins refresh every app.
    member_user_id: Option<&'a str>,
    project_id: Option<&'a str>,
}

impl RefreshScope<'_> {
    fn push_conditions(&self, query: &mut QueryBuilder<Sqlite>) {
        crate::project_rbac::push_visible_projects(query, "v.project_id", self.member_user_id);
        if let Some(project_id) = self.project_id {
            query
                .push(" AND v.project_id = ")
                .push_bind(project_id.to_string());
        }
    }
}

/// Crashlytics is read with the stores when someone asks.
async fn mark_crash_reads_due(
    pool: &SqlitePool,
    scope: &RefreshScope<'_>,
) -> sqlx::Result<Vec<String>> {
    let mut query = QueryBuilder::<Sqlite>::new(
        "UPDATE firebase_apps SET next_read_at = 0 WHERE rowid IN ( \
           SELECT v.rowid FROM firebase_apps v WHERE 1 = 1",
    );
    scope.push_conditions(&mut query);
    query.push(") RETURNING project_id");
    query.build_query_scalar().fetch_all(pool).await
}

struct Marked {
    /// Rows the monitor reads next.
    apps: HashSet<AppKey>,
    /// Rows read moments ago already count as read.
    progress: StoreVitalsRefresh,
}

/// Mark the scope's apps due so the monitor reads them next, skipping rows
/// read in the last few seconds. The longest unread go first, so asking again
/// moves on even while a store keeps refusing some of them.
async fn mark_due(
    pool: &SqlitePool,
    scope: &RefreshScope<'_>,
    now: i64,
    limit: i64,
) -> sqlx::Result<Marked> {
    discover_apps(pool).await?;
    let fresh_since = now - MANUAL_REFRESH_COOLDOWN_SECS;
    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT COUNT(*), COUNT(CASE WHEN v.error IS NULL AND v.refreshed_at >= ",
    );
    query
        .push_bind(fresh_since)
        .push(" THEN 1 END) FROM store_app_vitals v WHERE 1 = 1");
    scope.push_conditions(&mut query);
    let (total, read): (i64, i64) = query.build_query_as().fetch_one(pool).await?;

    let mut query = QueryBuilder::<Sqlite>::new(
        "UPDATE store_app_vitals SET next_refresh_at = 0 WHERE rowid IN ( \
           SELECT v.rowid FROM store_app_vitals v \
           WHERE (v.error IS NOT NULL OR v.refreshed_at IS NULL OR v.refreshed_at < ",
    );
    query.push_bind(fresh_since).push(")");
    scope.push_conditions(&mut query);
    query
        .push(" ORDER BY v.next_refresh_at - CASE WHEN v.error IS NULL THEN ")
        .push_bind(REFRESH_AFTER_SECS)
        .push(" ELSE ")
        .push_bind(RETRY_AFTER_SECS)
        .push(" END, v.rowid LIMIT ")
        .push_bind(limit)
        .push(") RETURNING project_id, store, app_identifier");
    let apps = query
        .build_query_as::<AppKey>()
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
    Ok(Marked {
        apps,
        progress: StoreVitalsRefresh {
            total,
            read,
            failed: 0,
            waiting: total - read,
        },
    })
}

async fn load_vitals(state: &AppState, auth: &AuthUser) -> Result<StoreVitalsResponse, ApiFailure> {
    let privileged = auth.0.role == "owner" || auth.0.role == "admin";
    let rows = sqlx::query_as::<_, VitalsRow>(
        "SELECT v.project_id, p.name AS project_name, v.store, v.app_identifier, v.vitals_json, \
         v.issues_json, v.installs_json, v.error, v.refreshed_at, v.next_refresh_at, v.reading_since, \
         v.checked_at, COALESCE(v.problem, v.sync_problem) AS problem \
         FROM store_app_vitals v JOIN projects p ON p.id = v.project_id \
         WHERE ?1 OR EXISTS (SELECT 1 FROM project_members pm \
           WHERE pm.project_id = v.project_id AND pm.user_id = ?2) \
         ORDER BY p.name COLLATE NOCASE, v.store, v.app_identifier",
    )
    .bind(privileged)
    .bind(&auth.0.user_id)
    .fetch_all(&state.db)
    .await
    .map_err(map_store_error("Failed to load store vitals"))?;
    let now = now_unix();
    let apps = rows
        .into_iter()
        .filter(|row| auth.0.allows_project(&row.project_id))
        .filter_map(|row| {
            let store = row.store.parse::<ReleaseStore>().ok()?;
            let mut versions = None;
            let vitals = row
                .vitals_json
                .and_then(|raw| serde_json::from_str::<Vec<StoredVital>>(&raw).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|stored| {
                    versions = versions.take().or(stored.versions);
                    stored.vital
                })
                .collect();
            Some(StoreAppVitals {
                status: row.read.status(now),
                project_id: row.project_id,
                project_name: row.project_name,
                store,
                app_identifier: row.app_identifier,
                vitals,
                versions,
                installs: row
                    .installs_json
                    .and_then(|raw| serde_json::from_str(&raw).ok()),
                issues: row
                    .issues_json
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default(),
                refreshed_at: row.refreshed_at,
                error: row.error,
            })
        })
        .collect();
    let firebase = crate::firebase::reads(&state.db, (!privileged).then_some(&auth.0.user_id), now)
        .await
        .map_err(map_store_error("Failed to load store vitals"))?
        .into_iter()
        .filter(|read| auth.0.allows_project(&read.project_id))
        .collect();
    Ok(StoreVitalsResponse {
        apps,
        firebase,
        refresh: None,
    })
}

/// The app a store connection names. New pipelines publish from their
/// workflow file and have no saved settings; any of them reads the store with
/// the app's account, and one with settings for the same app goes first.
macro_rules! connected_apps {
    ($store:literal) => {
        concat!(
            "SELECT a.project_id, p.id, -1, TRIM(a.app_identifier) \
             FROM project_store_connections a JOIN pipelines p ON p.id = ( \
               SELECT p2.id FROM pipelines p2 WHERE p2.project_id = a.project_id \
               ORDER BY EXISTS (SELECT 1 FROM pipeline_publish_targets t2 \
                 WHERE t2.pipeline_id = p2.id AND t2.store = '",
            $store,
            "'), p2.created_at, p2.id LIMIT 1) \
             WHERE TRIM(COALESCE(a.app_identifier, '')) <> '' AND a.store = '",
            $store,
            "'"
        )
    };
}

/// Google Play apps named by a pipeline's saved settings: the expected
/// package, else the package its last passing credentials check reached, else
/// the app's own Google Play connection when the pipeline uses that.
macro_rules! configured_play_apps {
    () => {
        concat!(
            "SELECT p.project_id, t.pipeline_id, t.updated_at, \
           COALESCE(NULLIF(TRIM(json_extract(t.config, '$.package_name')), ''), \
             c.package_name, NULLIF(TRIM(a.app_identifier), '')) AS package_name \
         FROM pipeline_publish_targets t JOIN pipelines p ON p.id = t.pipeline_id \
         LEFT JOIN pipeline_google_play_checks c ON c.pipeline_id = t.pipeline_id AND c.ok = 1 \
         LEFT JOIN project_store_connections a ON a.project_id = p.project_id \
           AND a.store = 'google_play' \
           AND TRIM(COALESCE(json_extract(t.config, '$.service_account_secret'), '')) = '' \
         WHERE t.store = 'google_play' \
         UNION ALL ",
            connected_apps!("google_play")
        )
    };
}

/// App Store apps named by a pipeline set up to publish to App Store Connect:
/// its iOS signing's app bundle id (the shortest one, since extensions extend
/// the app's id), read with that signing's API key, a shared one or the app's
/// connection.
macro_rules! configured_app_store_apps {
    () => {
        concat!(
            "SELECT p.project_id, t.pipeline_id, t.updated_at, \
           (SELECT TRIM(j.value) FROM json_each(s.bundle_ids_json) j \
            WHERE TRIM(j.value) <> '' ORDER BY length(TRIM(j.value)), TRIM(j.value) LIMIT 1) \
             AS bundle_id \
         FROM pipeline_publish_targets t JOIN pipelines p ON p.id = t.pipeline_id \
         JOIN pipeline_ios_signing_settings s ON s.pipeline_id = t.pipeline_id \
         WHERE t.store = 'app_store' AND (s.api_key_id IS NOT NULL \
             OR s.shared_api_key_id IS NOT NULL \
             OR EXISTS (SELECT 1 FROM project_store_connections a \
               WHERE a.project_id = p.project_id AND a.store = 'app_store')) \
           AND json_valid(s.bundle_ids_json) \
         UNION ALL ",
            connected_apps!("app_store")
        )
    };
}

/// Track every app a project has released, read through the pipeline of its
/// newest release, and every app a pipeline is set up to publish, so an app
/// shows (and releases made outside Oore are found) before Oore has
/// released it.
pub(crate) async fn discover_apps(pool: &SqlitePool) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO store_app_vitals (project_id, store, app_identifier, pipeline_id) \
         SELECT r.project_id, 'google_play', r.package_name, b.pipeline_id \
         FROM releases r JOIN builds b ON b.id = r.build_id \
         WHERE r.store = 'google_play' AND r.package_name IS NOT NULL \
           AND r.created_at = (SELECT MAX(r2.created_at) FROM releases r2 \
             WHERE r2.project_id = r.project_id AND r2.store = 'google_play' \
               AND r2.package_name = r.package_name) \
         ON CONFLICT (project_id, store, app_identifier) \
         DO UPDATE SET pipeline_id = excluded.pipeline_id",
    )
    .execute(pool)
    .await?;
    // A released app keeps the pipeline of its newest release; among
    // pipelines set up for the same app, the most recently saved one reads it.
    sqlx::query(concat!(
        "INSERT INTO store_app_vitals (project_id, store, app_identifier, pipeline_id) \
         SELECT project_id, 'google_play', package_name, pipeline_id FROM (",
        configured_play_apps!(),
        ") WHERE package_name IS NOT NULL \
         ORDER BY updated_at \
         ON CONFLICT (project_id, store, app_identifier) \
         DO UPDATE SET pipeline_id = excluded.pipeline_id \
         WHERE NOT EXISTS (SELECT 1 FROM releases r \
           WHERE r.project_id = excluded.project_id AND r.store = 'google_play' \
             AND r.package_name = excluded.app_identifier)"
    ))
    .execute(pool)
    .await?;
    // An app that was only configured goes away once no pipeline names it.
    sqlx::query(concat!(
        "DELETE FROM store_app_vitals AS v WHERE v.store = 'google_play' \
           AND NOT EXISTS (SELECT 1 FROM releases r WHERE r.project_id = v.project_id \
             AND r.store = 'google_play' AND r.package_name = v.app_identifier) \
           AND NOT EXISTS (SELECT 1 FROM (",
        configured_play_apps!(),
        ") c WHERE c.project_id = v.project_id AND c.package_name = v.app_identifier)"
    ))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO store_app_vitals (project_id, store, app_identifier, pipeline_id, asc_app_id) \
         SELECT r.project_id, 'app_store', l.bundle_id, l.pipeline_id, l.asc_app_id \
         FROM app_store_release_links l JOIN releases r ON r.id = l.release_id \
         WHERE r.created_at = (SELECT MAX(r2.created_at) FROM app_store_release_links l2 \
             JOIN releases r2 ON r2.id = l2.release_id \
             WHERE r2.project_id = r.project_id AND l2.bundle_id = l.bundle_id) \
         ON CONFLICT (project_id, store, app_identifier) \
         DO UPDATE SET pipeline_id = excluded.pipeline_id, \
           asc_app_id = COALESCE(excluded.asc_app_id, store_app_vitals.asc_app_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(concat!(
        "INSERT INTO store_app_vitals (project_id, store, app_identifier, pipeline_id) \
         SELECT project_id, 'app_store', bundle_id, pipeline_id FROM (",
        configured_app_store_apps!(),
        ") WHERE bundle_id IS NOT NULL \
         ORDER BY updated_at \
         ON CONFLICT (project_id, store, app_identifier) \
         DO UPDATE SET pipeline_id = excluded.pipeline_id \
         WHERE NOT EXISTS (SELECT 1 FROM app_store_release_links l \
           JOIN releases r ON r.id = l.release_id \
           WHERE r.project_id = excluded.project_id AND l.bundle_id = excluded.app_identifier)"
    ))
    .execute(pool)
    .await?;
    sqlx::query(concat!(
        "DELETE FROM store_app_vitals AS v WHERE v.store = 'app_store' \
           AND NOT EXISTS (SELECT 1 FROM app_store_release_links l \
             JOIN releases r ON r.id = l.release_id \
             WHERE r.project_id = v.project_id AND l.bundle_id = v.app_identifier) \
           AND NOT EXISTS (SELECT 1 FROM (",
        configured_app_store_apps!(),
        ") c WHERE c.project_id = v.project_id AND c.bundle_id = v.app_identifier)"
    ))
    .execute(pool)
    .await?;
    Ok(())
}

struct StoreRead {
    vitals: Vec<StoreVital>,
    versions: Option<Vec<StoreVersionVitals>>,
    issues: Vec<StoreErrorIssue>,
    asc_app_id: Option<String>,
}

/// A row claimed for reading: its key, credentials and the claim's
/// `next_refresh_at`, which tells whether someone asked for a new read while
/// this one ran.
#[derive(Debug, Clone, FromRow)]
struct DueRow {
    rowid: i64,
    project_id: String,
    store: String,
    app_identifier: String,
    pipeline_id: String,
    asc_app_id: Option<String>,
    claimed_until: i64,
}

/// Claim up to `limit` due rows by pushing their `next_refresh_at` out, so
/// no other pass reads them at the same time. A row someone asks for again
/// while it is in `reading` stays due until that read is over.
async fn claim_apps(
    pool: &SqlitePool,
    now: i64,
    limit: usize,
    reading: impl Iterator<Item = i64>,
) -> sqlx::Result<Vec<DueRow>> {
    let reading = serde_json::json!(reading.collect::<Vec<_>>()).to_string();
    sqlx::query_as::<_, DueRow>(
        "UPDATE store_app_vitals SET next_refresh_at = ?1, reading_since = ?2 WHERE rowid IN ( \
           SELECT rowid FROM store_app_vitals WHERE next_refresh_at <= ?2 \
             AND rowid NOT IN (SELECT value FROM json_each(?4)) \
           ORDER BY next_refresh_at LIMIT ?3) \
         RETURNING rowid, project_id, store, app_identifier, pipeline_id, asc_app_id, \
           next_refresh_at AS claimed_until",
    )
    .bind(now + CLAIM_SECS)
    .bind(now)
    .bind(limit as i64)
    .bind(reading)
    .fetch_all(pool)
    .await
}

/// Read every due row, a few at a time. A row is claimed when its read
/// starts, so a stop in the middle leaves the rest due. This task alone
/// writes, one row after the other.
/// `changed` hears of each project whose read began (`true`) or ended.
async fn refresh_due<F>(
    pool: &SqlitePool,
    read: impl Fn(DueRow) -> F,
    changed: impl Fn(&str, bool),
) -> sqlx::Result<()>
where
    F: Future<Output = anyhow::Result<StoreRead>> + Send + 'static,
{
    let mut reads = JoinSet::new();
    let mut reading: HashMap<Id, (DueRow, i64)> = HashMap::new();
    loop {
        let free = APPS_AT_ONCE - reads.len();
        if free > 0 {
            let started = now_unix();
            let busy = reading.values().map(|(row, _)| row.rowid);
            match claim_apps(pool, started, free, busy).await {
                Ok(rows) => {
                    for row in rows {
                        changed(&row.project_id, true);
                        let read = tokio::time::timeout(APP_READ_LIMIT, read(row.clone()));
                        reading.insert(reads.spawn(read).id(), (row, started));
                    }
                }
                Err(error) if reads.is_empty() => return Err(error),
                Err(error) => error!(%error, "store vitals: failed to claim due apps"),
            }
        }
        let (id, read) = tokio::select! {
            done = reads.join_next_with_id() => match done {
                None => return Ok(()),
                Some(Ok((id, Ok(read)))) => (id, read),
                Some(Ok((id, Err(_)))) => (id, Err(anyhow::anyhow!(
                    "the store did not answer within {} seconds",
                    APP_READ_LIMIT.as_secs()
                ))),
                Some(Err(error)) => (error.id(), Err(error.into())),
            },
            // Someone asked for a refresh while a slow store is being read.
            () = MONITOR_WAKE.notified(), if !reads.is_empty() => continue,
        };
        let Some((row, started)) = reading.remove(&id) else {
            continue;
        };
        let failed = read.is_err();
        let again = match record_read(pool, &row, started, read).await {
            Ok(again) => again,
            Err(error) => {
                error!(%error, app = %row.app_identifier, "store vitals: failed to record a store read");
                continue;
            }
        };
        changed(&row.project_id, false);
        // No refresh may be waiting; then nobody hears it.
        let _ = READ_DONE.send(FinishedRead {
            app: AppKey {
                project_id: row.project_id,
                store: row.store,
                app_identifier: row.app_identifier,
            },
            started,
            failed,
            again,
        });
    }
}

fn stored_vitals(
    vitals: Vec<StoreVital>,
    mut versions: Option<Vec<StoreVersionVitals>>,
) -> Vec<StoredVital> {
    vitals
        .into_iter()
        .map(|vital| StoredVital {
            vital,
            versions: versions.take(),
        })
        .collect()
}

/// Store a read's result. A read never overwrites numbers from a read that
/// started after it, and a manual refresh requested while it ran stays due.
/// Returns whether one was.
async fn record_read(
    pool: &SqlitePool,
    row: &DueRow,
    started: i64,
    read: anyhow::Result<StoreRead>,
) -> sqlx::Result<bool> {
    let mut problem = None;
    let (vitals_json, issues_json, asc_app_id, error, next_refresh_at) = match read {
        Ok(read) => (
            Some(
                serde_json::to_string(&stored_vitals(read.vitals, read.versions))
                    .unwrap_or_default(),
            ),
            Some(serde_json::to_string(&read.issues).unwrap_or_default()),
            read.asc_app_id,
            None,
            started + REFRESH_AFTER_SECS,
        ),
        Err(error) => {
            warn!(%error, project_id = %row.project_id, app = %row.app_identifier, "store vitals read failed");
            let explained = match error.downcast_ref::<Explained>() {
                Some(explained) => explained.problem.clone(),
                None => crate::store_problem::explain(store_name(&row.store), None, &error),
            };
            problem = serde_json::to_string(&explained).ok();
            (
                None,
                None,
                None,
                Some(format!("{error:#}")),
                started + RETRY_AFTER_SECS,
            )
        }
    };
    // On failure keep the last good numbers; the error explains why they
    // are stale.
    let next: Option<i64> = sqlx::query_scalar(
        "UPDATE store_app_vitals SET \
           vitals_json = COALESCE(?1, vitals_json), issues_json = COALESCE(?2, issues_json), \
           asc_app_id = COALESCE(?3, asc_app_id), error = ?4, problem = ?11, \
           reading_since = NULL, checked_at = ?12, \
           refreshed_at = CASE WHEN ?4 IS NULL THEN ?5 ELSE refreshed_at END, \
           next_refresh_at = CASE WHEN next_refresh_at = ?6 THEN ?7 ELSE next_refresh_at END \
         WHERE project_id = ?8 AND store = ?9 AND app_identifier = ?10 \
           AND (refreshed_at IS NULL OR refreshed_at <= ?5) \
         RETURNING next_refresh_at",
    )
    .bind(vitals_json)
    .bind(issues_json)
    .bind(asc_app_id)
    .bind(error)
    .bind(started)
    .bind(row.claimed_until)
    .bind(next_refresh_at)
    .bind(&row.project_id)
    .bind(&row.store)
    .bind(&row.app_identifier)
    .bind(problem)
    .bind(now_unix())
    .fetch_optional(pool)
    .await?;
    Ok(next == Some(0))
}

/// The pace of the calls to one store account, shared by its apps.
fn pace(account: &str, (calls, window): (usize, Duration)) -> Arc<Pace> {
    static PACES: LazyLock<Mutex<HashMap<String, Arc<Pace>>>> = LazyLock::new(Mutex::default);
    let mut paces = PACES.lock().unwrap_or_else(PoisonError::into_inner);
    let pace = paces.entry(account.to_string());
    Arc::clone(pace.or_insert_with(|| Arc::new(Pace::new(calls, window))))
}

/// The account that Google counts Reporting API calls for: the Cloud project,
/// which the service account's address names after the `@`.
fn reporting_account(service_account: &str) -> anyhow::Result<String> {
    let email = oore_google_play::service_account_email(service_account)?;
    let project = email
        .split_once('@')
        .map_or(&*email, |(_, project)| project);
    Ok(format!("reporting {project}"))
}

fn note_play_error(account: &str, error: &anyhow::Error) {
    if let Some(refused) = error.downcast_ref::<PlayApiError>()
        && refused.status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        note_rate_limit(account, refused.retry_after);
    }
}

/// The numbers of a Google Play app. Who has which version comes from another
/// place and is kept on its own, so neither waits for or fails the other.
async fn read_play(
    state: &AppState,
    http: &reqwest::Client,
    row: &DueRow,
) -> anyhow::Result<StoreRead> {
    let (read, ()) = tokio::join!(
        read_play_vitals(state, http, row),
        crate::play_installs::refresh(
            state,
            http,
            &row.project_id,
            &row.pipeline_id,
            &row.app_identifier
        ),
    );
    read
}

async fn read_play_vitals(
    state: &AppState,
    http: &reqwest::Client,
    row: &DueRow,
) -> anyhow::Result<StoreRead> {
    let (service_account, _) = crate::release_store::play_service_account(
        &state.db,
        &state.encryption_key,
        &row.project_id,
        &row.pipeline_id,
    )
    .await?;
    let account = &reporting_account(&service_account)?;
    let pace = &*pace(account, REPORTING_CALLS);
    let package = &row.app_identifier;
    let (crash, anr, issues, versions) = google_tokens::with_token(
        http,
        &service_account,
        oore_google_play::REPORTING_SCOPE,
        |token| async move {
            check_rate_limit(account)?;
            let rate = |kind| oore_google_play::app_vitals_rate(http, pace, &token, package, kind);
            let (crash, anr, issues) = tokio::try_join!(
                rate(PlayVitalsKind::CrashRate),
                rate(PlayVitalsKind::AnrRate),
                oore_google_play::top_error_issues(http, pace, &token, package, TOP_ISSUES),
            )
            .inspect_err(|error| note_play_error(account, error))?;
            let versions = version_vitals(http, pace, &token, package, &crash, &anr).await;
            Ok((crash, anr, issues, versions))
        },
    )
    .await?;
    let names = version_names(&state.db, &row.project_id).await?;
    // The app's own numbers stand without its versions.
    let versions = match versions {
        Ok(versions) => Some(
            versions
                .into_iter()
                .map(|version| StoreVersionVitals {
                    version_name: names.get(&version.version_code).cloned(),
                    ..version
                })
                .collect(),
        ),
        Err(error) => {
            note_play_error(account, &error);
            warn!(%error, app = %package, "store vitals per version could not be read");
            None
        }
    };
    Ok(StoreRead {
        vitals: vec![
            play_vital(StoreVitalKind::CrashRate, &crash, PLAY_CRASH_THRESHOLD),
            play_vital(StoreVitalKind::AnrRate, &anr, PLAY_ANR_THRESHOLD),
        ],
        versions,
        issues: issues
            .into_iter()
            .map(|issue| play_issue(issue, &names))
            .collect(),
        asc_app_id: None,
    })
}

/// Version names by version code, from the project's Google Play releases,
/// else its builds; the newest one names a code used twice.
pub(crate) async fn version_names(
    pool: &SqlitePool,
    project_id: &str,
) -> sqlx::Result<HashMap<i64, String>> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT version_code, version_name FROM ( \
           SELECT version_code, version_name, created_at, 0 AS released FROM builds \
           WHERE project_id = ?1 AND version_code IS NOT NULL AND version_name IS NOT NULL \
           UNION ALL \
           SELECT version_code, version_name, created_at, 1 FROM releases \
           WHERE project_id = ?1 AND store = 'google_play' \
             AND version_code IS NOT NULL AND version_name IS NOT NULL) \
         ORDER BY released, created_at",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// The rates of each version on the newest day of the app's own rates.
async fn version_vitals(
    http: &reqwest::Client,
    pace: &Pace,
    token: &str,
    package: &str,
    crash: &[PlayVitalsDay],
    anr: &[PlayVitalsDay],
) -> anyhow::Result<Vec<StoreVersionVitals>> {
    let rates = async |days: &[PlayVitalsDay], kind| match days.last() {
        Some(day) => {
            oore_google_play::version_vitals_rates(http, pace, token, package, kind, &day.date)
                .await
        }
        None => Ok(Vec::new()),
    };
    let (crash_rates, anr_rates) = tokio::try_join!(
        rates(crash, PlayVitalsKind::CrashRate),
        rates(anr, PlayVitalsKind::AnrRate),
    )?;
    Ok(merge_versions(
        crash_rates,
        crash.last().and_then(|day| day.users),
        anr_rates,
        anr.last().and_then(|day| day.users),
    ))
}

/// One entry per version, newest version code first. Keeps the most used
/// versions and always the newest, which may have only just gone out.
fn merge_versions(
    crash: Vec<PlayVersionRate>,
    crash_users: Option<i64>,
    anr: Vec<PlayVersionRate>,
    anr_users: Option<i64>,
) -> Vec<StoreVersionVitals> {
    let mut by_code: HashMap<i64, StoreVersionVitals> = HashMap::new();
    for (rates, app_users, is_crash) in [(crash, crash_users, true), (anr, anr_users, false)] {
        for rate in rates {
            let version = by_code
                .entry(rate.version_code)
                .or_insert(StoreVersionVitals {
                    version_code: rate.version_code,
                    version_name: None,
                    crash_rate: None,
                    anr_rate: None,
                    users: None,
                    share: None,
                });
            if is_crash {
                version.crash_rate = rate.rate_7d;
            } else {
                version.anr_rate = rate.rate_7d;
            }
            if version.users.is_none() {
                version.users = rate.users;
                version.share = match (rate.users, app_users) {
                    // Both counts are rounded, so a version can pass the app.
                    (Some(users), Some(all)) if all > 0 => {
                        Some((users as f64 / all as f64).min(1.0))
                    }
                    _ => None,
                };
            }
        }
    }
    let newest = by_code.keys().max().copied();
    let mut versions: Vec<StoreVersionVitals> = by_code.into_values().collect();
    versions.sort_by_key(|version| {
        std::cmp::Reverse((
            Some(version.version_code) == newest,
            version.users,
            version.version_code,
        ))
    });
    versions.truncate(MAX_VERSIONS);
    versions.sort_by_key(|version| std::cmp::Reverse(version.version_code));
    versions
}

/// `days` come oldest first and reach back further than the points shown.
fn play_vital(kind: StoreVitalKind, days: &[PlayVitalsDay], threshold: f64) -> StoreVital {
    let latest = days.iter().rev().find(|day| day.rate_28d.is_some());
    let period_before = |day: &PlayVitalsDay| {
        let date = chrono::NaiveDate::parse_from_str(&day.date, "%Y-%m-%d").ok()?;
        Some((date - chrono::Duration::days(PLAY_PERIOD_DAYS)).to_string())
    };
    // Google leaves out days without data, so go by date, not by count.
    let period_start = days.last().and_then(period_before);
    let previous_day = latest.and_then(period_before);
    StoreVital {
        kind,
        value: latest.and_then(|day| day.rate_28d),
        unit: "ratio".to_string(),
        threshold: Some(threshold),
        points: days
            .iter()
            .filter(|day| Some(&day.date) > period_start.as_ref())
            .map(|day| StoreVitalPoint {
                label: day.date.clone(),
                value: day.rate,
                users: day.users,
            })
            .collect(),
        previous: previous_day
            .and_then(|date| days.iter().find(|day| day.date == date))
            .and_then(|day| day.rate_28d),
        measured_through: latest.map(|day| day.date.clone()),
        // A day without a rolling rate does not end the stretch.
        over_since: days
            .iter()
            .rev()
            .filter_map(|day| day.rate_28d.map(|rate| (day, rate)))
            .take_while(|(_, rate)| *rate >= threshold)
            .last()
            .map(|(day, _)| day.date.clone()),
    }
}

fn play_issue(issue: PlayErrorIssue, names: &HashMap<i64, String>) -> StoreErrorIssue {
    let version = |code: Option<i64>| {
        code.map(|version_code| StoreAppVersion {
            version_code,
            version_name: names.get(&version_code).cloned(),
        })
    };
    StoreErrorIssue {
        kind: match issue.kind.as_str() {
            "APPLICATION_NOT_RESPONDING" => "anr".to_string(),
            kind => kind.to_lowercase(),
        },
        cause: issue.cause,
        location: issue.location,
        reports: issue.reports,
        users: issue.users,
        last_reported_at: issue
            .last_report_time
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(&time).ok())
            .map(|time| time.timestamp()),
        first_version: version(issue.first_version_code),
        last_version: version(issue.last_version_code),
        url: issue.url,
    }
}

async fn read_app_store(
    state: &AppState,
    http: &reqwest::Client,
    row: &DueRow,
) -> anyhow::Result<StoreRead> {
    let creds = crate::app_store_publish::load_credentials(state, &row.pipeline_id).await?;
    check_rate_limit(&creds.key_id)?;
    let failed = |error: AscError| {
        if error.is_rate_limited() {
            note_rate_limit(&creds.key_id, None);
        }
        anyhow::Error::new(error)
    };
    let pace = pace(&creds.key_id, APP_STORE_CALLS);
    let asc = AppStoreConnect::new(http, &creds, &state.db);
    let app_id = match &row.asc_app_id {
        Some(id) => id.clone(),
        None => {
            pace.turn().await;
            asc.find_app_id(&row.app_identifier)
                .await
                .map_err(failed)?
                .with_context(|| {
                    format!(
                        "no App Store Connect app has bundle id {}",
                        row.app_identifier
                    )
                })?
        }
    };
    pace.turn().await;
    let metrics = asc.perf_power_metrics(&app_id).await.map_err(failed)?;
    Ok(StoreRead {
        vitals: parse_xcode_metrics(&metrics),
        versions: None,
        issues: Vec::new(),
        asc_app_id: Some(app_id),
    })
}

/// Picks hang rate and launch time from Apple's Xcode metrics document: the
/// iOS product, the typical (50th percentile) user, the all-iPhones dataset
/// where there is one, one point per app version. A metric without a typical
/// figure is left out rather than shown as something it is not.
fn parse_xcode_metrics(document: &Value) -> Vec<StoreVital> {
    let Some(products) = document["productData"].as_array() else {
        return Vec::new();
    };
    let Some(product) = products
        .iter()
        .find(|product| {
            product["platform"]
                .as_str()
                .is_some_and(|platform| platform.eq_ignore_ascii_case("ios"))
        })
        .or_else(|| products.first())
    else {
        return Vec::new();
    };
    let categories = product["metricCategories"].as_array();
    [
        (StoreVitalKind::HangRate, "HANG", "hang"),
        (StoreVitalKind::LaunchTime, "LAUNCH", "launch"),
    ]
    .into_iter()
    .filter_map(|(kind, category, metric_hint)| {
        let metrics = categories?
            .iter()
            .find(|entry| entry["identifier"] == category)?["metrics"]
            .as_array()?;
        let metric = metrics
            .iter()
            .find(|metric| {
                metric["identifier"]
                    .as_str()
                    .is_some_and(|id| id.to_lowercase().contains(metric_hint))
            })
            .or_else(|| metrics.first())?;
        let datasets = metric["datasets"].as_array()?;
        let criteria = |dataset: &Value, key: &str| {
            dataset["filterCriteria"][key]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
        };
        let dataset = datasets
            .iter()
            .filter(|dataset| {
                matches!(
                    criteria(dataset, "percentile").trim_prefix("percentile."),
                    "fifty" | ""
                )
            })
            .min_by_key(|dataset| match criteria(dataset, "device").as_str() {
                "all_iphones" => 0,
                "all_ipads" => 1,
                _ => 2,
            })?;
        let points: Vec<StoreVitalPoint> = dataset["points"].as_array().map_or_default(|points| {
            points
                .iter()
                .map(|point| StoreVitalPoint {
                    label: point["version"].as_str().unwrap_or_default().to_string(),
                    value: point["value"].as_f64(),
                    users: None,
                })
                .collect()
        });
        Some(StoreVital {
            kind,
            value: points.iter().rev().find_map(|point| point.value),
            unit: metric["unit"]["displayName"]
                .as_str()
                .or_else(|| metric["unit"]["identifier"].as_str())
                .unwrap_or_default()
                .to_string(),
            threshold: None,
            points,
            previous: None,
            measured_through: None,
            over_since: None,
        })
    })
    .collect()
}

/// Who a row is read as, to say who was refused.
async fn account_of(state: &AppState, row: &DueRow) -> Option<String> {
    if row.store == "google_play" {
        crate::release_store::play_account(state, &row.project_id, &row.pipeline_id).await
    } else {
        let key = crate::app_store_publish::load_credentials(state, &row.pipeline_id).await;
        key.ok().map(|key| key.key_id)
    }
}

pub fn start_store_vitals_monitor(state: Arc<AppState>) {
    tokio::spawn(async move {
        let http = match reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
        {
            Ok(http) => http,
            Err(error) => {
                error!(%error, "store vitals monitor could not build its HTTP client");
                return;
            }
        };
        let read = |row: DueRow| {
            let (state, http) = (Arc::clone(&state), http.clone());
            async move {
                let read = match row.store.as_str() {
                    "google_play" => read_play(&state, &http, &row).await,
                    _ => read_app_store(&state, &http, &row).await,
                };
                match read {
                    Ok(read) => Ok(read),
                    Err(error) => {
                        let account = account_of(&state, &row).await;
                        let problem =
                            crate::store_problem::explain(store_name(&row.store), account, &error);
                        Err(Explained { problem, error }.into())
                    }
                }
            }
        };
        // Reads that a stop cut off are started again.
        if let Err(error) = sqlx::query(
            "UPDATE store_app_vitals SET reading_since = NULL, next_refresh_at = 0 \
             WHERE reading_since IS NOT NULL",
        )
        .execute(&state.db)
        .await
        {
            error!(%error, "store vitals: failed to resume reads");
        }
        let changed = |project_id: &str, reading| state.events.store_changed(project_id, reading);
        loop {
            if let Err(error) = discover_apps(&state.db).await {
                error!(%error, "store vitals: failed to discover apps");
            } else if let Err(error) = refresh_due(&state.db, read, changed).await {
                error!(%error, "store vitals: failed to claim due apps");
            }
            tokio::select! {
                _ = tokio::time::sleep(MONITOR_INTERVAL) => {}
                _ = MONITOR_WAKE.notified() => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Claims every due row, as one pass alone does.
    async fn claim_due(pool: &SqlitePool, now: i64) -> sqlx::Result<Vec<DueRow>> {
        claim_apps(pool, now, 100, std::iter::empty()).await
    }

    async fn pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'android', 0, 0), ('pl2', 'p1', 'android-beta', 0, 0), \
             ('pl3', 'p1', 'ios', 0, 0)",
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
             queued_at, created_at, updated_at) VALUES \
             ('b1', 'p1', 'pl1', 1, 'succeeded', 'manual', 0, 0, 0), \
             ('b2', 'p1', 'pl2', 2, 'succeeded', 'manual', 0, 0, 0), \
             ('b3', 'p1', 'pl3', 3, 'succeeded', 'manual', 0, 0, 0)",
            "INSERT INTO releases (id, project_id, build_id, store, track, package_name, state, \
             created_at, updated_at) VALUES \
             ('r1', 'p1', 'b1', 'google_play', 'production', 'com.shop', 'complete', 10, 10), \
             ('r2', 'p1', 'b2', 'google_play', 'beta', 'com.shop', 'rolling', 20, 20), \
             ('r3', 'p1', 'b3', 'app_store', 'app_store', NULL, 'complete', 30, 30)",
            "INSERT INTO app_store_release_links (release_id, pipeline_id, bundle_id, version, \
             build_number, config, asc_app_id, next_poll_at, created_at, updated_at) VALUES \
             ('r3', 'pl3', 'com.shop.ios', '1.0', '1', '{}', '6400000000', 0, 30, 30)",
        ])
        .await
    }

    #[tokio::test]
    async fn discovers_each_released_app_through_its_newest_release() {
        let pool = pool().await;
        discover_apps(&pool).await.unwrap();
        // Running again keeps one row per app.
        discover_apps(&pool).await.unwrap();

        let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT store, app_identifier, pipeline_id, asc_app_id FROM store_app_vitals ORDER BY store",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [
                (
                    "app_store".to_string(),
                    "com.shop.ios".to_string(),
                    "pl3".to_string(),
                    Some("6400000000".to_string())
                ),
                (
                    "google_play".to_string(),
                    "com.shop".to_string(),
                    "pl2".to_string(),
                    None
                ),
            ]
        );
    }

    async fn play_apps(pool: &SqlitePool) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT app_identifier, pipeline_id FROM store_app_vitals \
             WHERE store = 'google_play' ORDER BY app_identifier",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn discovers_google_play_apps_a_pipeline_is_set_up_for_before_their_first_release() {
        let pool = pool().await;
        for statement in [
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) VALUES \
             ('pl4', 'p1', 'wear', 0, 0), ('pl5', 'p1', 'tv', 0, 0), \
             ('pl6', 'p1', 'android-new', 0, 0), ('pl7', 'p1', 'android-unknown', 0, 0)",
            "INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, \
             created_at, updated_at) VALUES \
             ('t4', 'pl4', 'google_play', 1, \
              '{\"service_account_secret\":\"PLAY\",\"package_name\":\"com.shop.wear\",\"track\":\"internal\"}', 0, 0), \
             ('t5', 'pl5', 'google_play', 0, \
              '{\"service_account_secret\":\"PLAY\",\"track\":\"internal\"}', 0, 0), \
             ('t6', 'pl6', 'google_play', 1, \
              '{\"service_account_secret\":\"PLAY\",\"package_name\":\"com.shop\",\"track\":\"internal\"}', 0, 50), \
             ('t7', 'pl7', 'google_play', 1, \
              '{\"service_account_secret\":\"PLAY\",\"package_name\":\" \",\"track\":\"internal\"}', 0, 0)",
            "INSERT INTO pipeline_google_play_checks (pipeline_id, service_account_secret, \
             secret_version, ok, message, package_name, checked_at) VALUES \
             ('pl5', 'PLAY', 'v1', 1, 'ok', 'com.shop.tv', 0), \
             ('pl7', 'PLAY', 'v1', 0, 'denied', 'com.shop.denied', 0)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }

        discover_apps(&pool).await.unwrap();
        discover_apps(&pool).await.unwrap();

        // The released app stays with its newest release's pipeline.
        let expected = |rows: &[(&str, &str)]| {
            rows.iter()
                .map(|(app, pipeline)| (app.to_string(), pipeline.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            play_apps(&pool).await,
            expected(&[
                ("com.shop", "pl2"),
                ("com.shop.tv", "pl5"),
                ("com.shop.wear", "pl4")
            ])
        );

        // A pipeline that uses the app's connection publishes its package.
        sqlx::raw_sql(
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl10', 'p1', 'auto', 0, 0); \
             INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, \
               created_at, updated_at) VALUES \
             ('t10', 'pl10', 'google_play', 1, '{\"service_account_secret\":\"\"}', 0, 0); \
             INSERT INTO project_store_connections (id, project_id, store, \
               service_account_secret, app_identifier, created_at, updated_at) \
             VALUES ('c1', 'p1', 'google_play', 'PLAY', 'com.shop.auto', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        discover_apps(&pool).await.unwrap();
        assert!(
            play_apps(&pool)
                .await
                .contains(&("com.shop.auto".to_string(), "pl10".to_string()))
        );
        // One set up only in its workflow file has no saved settings, and the
        // connection alone is enough.
        for (statement, tracked) in [
            (
                "DELETE FROM pipeline_publish_targets WHERE id = 't10'",
                true,
            ),
            ("DELETE FROM project_store_connections", false),
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
            discover_apps(&pool).await.unwrap();
            let apps = play_apps(&pool).await;
            assert_eq!(apps.iter().any(|(app, _)| app == "com.shop.auto"), tracked);
        }

        // Moving the app to another pipeline follows it; dropping the
        // settings drops an app that was never released.
        sqlx::query(
            "UPDATE pipeline_publish_targets SET config = \
             '{\"service_account_secret\":\"PLAY\",\"package_name\":\"com.shop.tv\",\"track\":\"internal\"}', \
             updated_at = 60 WHERE id = 't6'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM pipeline_publish_targets WHERE id = 't4'")
            .execute(&pool)
            .await
            .unwrap();
        discover_apps(&pool).await.unwrap();

        assert_eq!(
            play_apps(&pool).await,
            expected(&[("com.shop", "pl2"), ("com.shop.tv", "pl6")])
        );
    }

    #[tokio::test]
    async fn discovers_app_store_apps_a_pipeline_is_set_up_for_before_their_first_release() {
        let pool = pool().await;
        for statement in [
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) VALUES \
             ('pl8', 'p1', 'ios-pulse', 0, 0), ('pl9', 'p1', 'ios-nokey', 0, 0)",
            "INSERT INTO pipeline_ios_signing_settings (id, pipeline_id, enabled, mode, \
             export_method, bundle_ids_json, api_key_id, created_at, updated_at) VALUES \
             ('s8', 'pl8', 1, 'api', 'app_store', \
              '[\"com.pulse.app.widget\",\"com.pulse.app\"]', 'KEY', 0, 0), \
             ('s9', 'pl9', 1, 'manual', 'app_store', '[\"com.nokey\"]', NULL, 0, 0)",
            "INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, \
             created_at, updated_at) VALUES \
             ('t8', 'pl8', 'app_store', 0, '{}', 0, 0), \
             ('t9', 'pl9', 'app_store', 1, '{}', 0, 0)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }

        discover_apps(&pool).await.unwrap();
        discover_apps(&pool).await.unwrap();

        let app_store = |pool: SqlitePool| async move {
            sqlx::query_as::<_, (String, String)>(
                "SELECT app_identifier, pipeline_id FROM store_app_vitals \
                 WHERE store = 'app_store' ORDER BY app_identifier",
            )
            .fetch_all(&pool)
            .await
            .unwrap()
        };
        // The released app keeps its release's pipeline; the configured app
        // shows by its main bundle id, not the widget's; a pipeline without
        // an API key can't read the store.
        assert_eq!(
            app_store(pool.clone()).await,
            [
                ("com.pulse.app".to_string(), "pl8".to_string()),
                ("com.shop.ios".to_string(), "pl3".to_string()),
            ]
        );

        // Once the app has a connection, every pipeline can read the store.
        sqlx::raw_sql(
            "INSERT INTO app_store_connect_keys (id, name, key_id, issuer_id, \
               private_key_encrypted, created_at, updated_at) \
             VALUES ('k1', 'Team', 'K', 'I', 'x', 0, 0); \
             INSERT INTO project_store_connections (id, project_id, store, \
               app_store_connect_key_id, created_at, updated_at) \
             VALUES ('c1', 'p1', 'app_store', 'k1', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        discover_apps(&pool).await.unwrap();
        assert!(
            app_store(pool.clone())
                .await
                .contains(&("com.nokey".to_string(), "pl9".to_string()))
        );
        sqlx::raw_sql(
            "DELETE FROM project_store_connections; \
             DELETE FROM pipeline_publish_targets WHERE id = 't8'",
        )
        .execute(&pool)
        .await
        .unwrap();
        discover_apps(&pool).await.unwrap();
        assert_eq!(
            app_store(pool.clone()).await,
            [("com.shop.ios".to_string(), "pl3".to_string())]
        );
    }

    const EVERY_APP: RefreshScope<'static> = RefreshScope {
        member_user_id: None,
        project_id: None,
    };

    fn day(date: &str, rate_28d: Option<f64>) -> PlayVitalsDay {
        PlayVitalsDay {
            date: date.to_string(),
            rate: Some(0.01),
            rate_28d,
            users: Some(100),
        }
    }

    fn read(value: f64) -> anyhow::Result<StoreRead> {
        Ok(StoreRead {
            vitals: vec![play_vital(
                StoreVitalKind::CrashRate,
                &[day("2026-12-21", Some(value))],
                PLAY_CRASH_THRESHOLD,
            )],
            versions: None,
            issues: Vec::new(),
            asc_app_id: None,
        })
    }

    async fn play_row(pool: &SqlitePool) -> (Option<String>, Option<String>, Option<i64>, i64) {
        sqlx::query_as(
            "SELECT vitals_json, error, refreshed_at, next_refresh_at FROM store_app_vitals \
             WHERE store = 'google_play'",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_claimed_row_is_read_once_and_a_refresh_during_the_read_stays_due() {
        let pool = pool().await;
        discover_apps(&pool).await.unwrap();

        let claimed = claim_due(&pool, 100).await.unwrap();
        assert_eq!(claimed.len(), 2);
        assert!(claim_due(&pool, 100).await.unwrap().is_empty());

        // Someone asks for a refresh while the read is running.
        assert_eq!(
            mark_due(&pool, &EVERY_APP, 110, MANUAL_REFRESH_LIMIT)
                .await
                .unwrap()
                .apps
                .len(),
            2
        );
        let play = claimed
            .iter()
            .find(|row| row.store == "google_play")
            .unwrap();
        assert!(record_read(&pool, play, 100, read(0.002)).await.unwrap());

        let (vitals, error, refreshed_at, next_refresh_at) = play_row(&pool).await;
        assert!(vitals.unwrap().contains("0.002"));
        assert_eq!((error, refreshed_at, next_refresh_at), (None, Some(100), 0));
    }

    #[tokio::test]
    async fn an_older_read_never_overwrites_a_newer_one() {
        let pool = pool().await;
        discover_apps(&pool).await.unwrap();
        let slow = claim_due(&pool, 100)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.store == "google_play")
            .unwrap();
        mark_due(&pool, &EVERY_APP, 150, MANUAL_REFRESH_LIMIT)
            .await
            .unwrap();
        let fast = claim_due(&pool, 150)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.store == "google_play")
            .unwrap();

        record_read(&pool, &fast, 150, read(0.002)).await.unwrap();
        record_read(&pool, &slow, 100, Err(anyhow::anyhow!("timed out")))
            .await
            .unwrap();
        record_read(&pool, &slow, 100, read(0.9)).await.unwrap();

        let (vitals, error, refreshed_at, next_refresh_at) = play_row(&pool).await;
        assert!(vitals.unwrap().contains("0.002"));
        assert_eq!(
            (error, refreshed_at, next_refresh_at),
            (None, Some(150), 150 + REFRESH_AFTER_SECS)
        );
    }

    #[tokio::test]
    async fn a_failed_read_keeps_the_last_numbers_and_retries_sooner() {
        let pool = pool().await;
        discover_apps(&pool).await.unwrap();
        let row = |rows: Vec<DueRow>| rows.into_iter().find(|r| r.store == "google_play").unwrap();
        let first = row(claim_due(&pool, 100).await.unwrap());
        assert!(!record_read(&pool, &first, 100, read(0.002)).await.unwrap());
        mark_due(&pool, &EVERY_APP, 200, MANUAL_REFRESH_LIMIT)
            .await
            .unwrap();
        let second = row(claim_due(&pool, 200).await.unwrap());

        record_read(
            &pool,
            &second,
            200,
            Err(anyhow::anyhow!("permission denied")),
        )
        .await
        .unwrap();

        let (vitals, error, refreshed_at, next_refresh_at) = play_row(&pool).await;
        assert!(vitals.unwrap().contains("0.002"));
        assert_eq!(
            (error.as_deref(), refreshed_at, next_refresh_at),
            (Some("permission denied"), Some(100), 200 + RETRY_AFTER_SECS)
        );
    }

    #[tokio::test]
    async fn manual_refresh_skips_rows_read_moments_ago() {
        let pool = pool().await;
        discover_apps(&pool).await.unwrap();
        for row in claim_due(&pool, 100).await.unwrap() {
            record_read(&pool, &row, 100, read(0.002)).await.unwrap();
        }

        let recent = mark_due(&pool, &EVERY_APP, 110, MANUAL_REFRESH_LIMIT)
            .await
            .unwrap();
        assert!(recent.apps.is_empty());
        assert_eq!(
            recent.progress,
            StoreVitalsRefresh {
                total: 2,
                read: 2,
                failed: 0,
                waiting: 0
            }
        );
        let not_a_member = RefreshScope {
            member_user_id: Some("u1"),
            project_id: None,
        };
        let theirs = mark_due(&pool, &not_a_member, 200, MANUAL_REFRESH_LIMIT)
            .await
            .unwrap();
        assert!(theirs.apps.is_empty());
        assert_eq!(theirs.progress, StoreVitalsRefresh::default());
        assert_eq!(
            mark_due(&pool, &EVERY_APP, 200, MANUAL_REFRESH_LIMIT)
                .await
                .unwrap()
                .apps
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn a_refresh_of_one_project_leaves_the_others_and_counts_what_waits() {
        let pool = pool().await;
        sqlx::query(
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p2', 'Many', 'u1', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('many', 'p2', 'android', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for n in 0..25 {
            sqlx::query(
                "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, \
                 trigger_type, queued_at, created_at, updated_at) \
                 VALUES (?1, 'p2', 'many', ?2, 'succeeded', 'manual', 0, 0, 0)",
            )
            .bind(format!("many-{n}"))
            .bind(n)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO releases (id, project_id, build_id, store, track, package_name, \
                 state, created_at, updated_at) \
                 VALUES (?1, 'p2', ?1, 'google_play', 'production', ?1, 'complete', 10, 10)",
            )
            .bind(format!("many-{n}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        let only = |project_id: &'static str| RefreshScope {
            member_user_id: None,
            project_id: Some(project_id),
        };

        let shop = mark_due(&pool, &only("p1"), 100, MANUAL_REFRESH_LIMIT)
            .await
            .unwrap();
        assert_eq!(shop.apps.len(), 2);
        assert!(shop.apps.iter().all(|app| app.project_id == "p1"));
        assert_eq!((shop.progress.total, shop.progress.waiting), (2, 2));

        let many = mark_due(&pool, &only("p2"), 100, MANUAL_REFRESH_LIMIT)
            .await
            .unwrap();
        assert_eq!(many.apps.len(), 20);
        assert_eq!((many.progress.total, many.progress.waiting), (25, 25));

        // The store refuses all twenty. Asking again reads the other five
        // before it tries those once more.
        sqlx::query("UPDATE store_app_vitals SET refreshed_at = 90, next_refresh_at = ?1")
            .bind(90 + REFRESH_AFTER_SECS)
            .execute(&pool)
            .await
            .unwrap();
        for app in &many.apps {
            sqlx::query(
                "UPDATE store_app_vitals SET error = 'no access', next_refresh_at = ?1 \
                 WHERE app_identifier = ?2",
            )
            .bind(100 + RETRY_AFTER_SECS)
            .bind(&app.app_identifier)
            .execute(&pool)
            .await
            .unwrap();
        }
        let again = mark_due(&pool, &only("p2"), 200, MANUAL_REFRESH_LIMIT)
            .await
            .unwrap();
        assert_eq!(again.apps.len(), 20);
        assert_eq!(again.apps.difference(&many.apps).count(), 5);
    }

    #[tokio::test]
    async fn a_refresh_counts_its_own_reads_and_says_what_still_waits() {
        let app = |name: &str| AppKey {
            project_id: "p1".to_string(),
            store: "google_play".to_string(),
            app_identifier: name.to_string(),
        };
        let (done, mut reads) = broadcast::channel(8);
        let mut refresh = StoreVitalsRefresh {
            total: 3,
            read: 0,
            failed: 0,
            waiting: 3,
        };
        for (name, started, failed, again) in [
            ("a", 99, false, false), // began before the refresh was asked for
            ("a", 100, true, true),  // so did this one, in the same second
            ("someone-elses", 100, false, false),
            ("a", 100, false, false),
            ("b", 101, true, false),
        ] {
            let app = app(name);
            done.send(FinishedRead {
                app,
                started,
                failed,
                again,
            })
            .unwrap();
        }

        let apps = HashSet::from([app("a"), app("b"), app("slow")]);
        let waited = tokio::time::timeout(
            Duration::from_millis(50),
            count_reads(&mut reads, apps, 100, &mut refresh),
        )
        .await;

        assert!(waited.is_err(), "the slow store is still being read");
        assert_eq!(
            refresh,
            StoreVitalsRefresh {
                total: 3,
                read: 2,
                failed: 1,
                waiting: 1
            }
        );
    }

    #[test]
    fn a_play_rate_compares_with_the_previous_period_and_says_since_when_it_is_high() {
        let start = chrono::NaiveDate::from_ymd_opt(2026, 10, 26).unwrap();
        // 57 days to 21 December; over the limit since 10 December, with a
        // short stretch over it before.
        let days: Vec<PlayVitalsDay> = (0..57)
            .map(|n| {
                let date = (start + chrono::Duration::days(n)).to_string();
                let rate = match date.as_str() {
                    "2026-11-23" => Some(0.012),
                    "2026-12-15" => None,
                    date if date >= "2026-12-10" => Some(0.0109),
                    _ => Some(0.004),
                };
                day(&date, rate)
            })
            .collect();

        let vital = play_vital(StoreVitalKind::CrashRate, &days, PLAY_CRASH_THRESHOLD);

        assert_eq!(vital.value, Some(0.0109));
        assert_eq!(vital.measured_through.as_deref(), Some("2026-12-21"));
        assert_eq!(vital.previous, Some(0.012));
        assert_eq!(vital.over_since.as_deref(), Some("2026-12-10"));
        assert_eq!(vital.points.len(), 28);
        assert_eq!(vital.points[0].label, "2026-11-24");
        assert_eq!(vital.points[27].users, Some(100));

        let calm = play_vital(StoreVitalKind::CrashRate, &days[..20], PLAY_CRASH_THRESHOLD);
        assert_eq!((calm.previous, calm.over_since), (None, None));
        // Days Google left out do not pull older ones into the last 28.
        let sparse = play_vital(
            StoreVitalKind::CrashRate,
            &[days[0].clone(), days[30].clone(), days[56].clone()],
            PLAY_CRASH_THRESHOLD,
        );
        assert_eq!(sparse.points.len(), 2);
        let empty = play_vital(StoreVitalKind::CrashRate, &[], PLAY_CRASH_THRESHOLD);
        assert_eq!((empty.value, empty.measured_through), (None, None));
    }

    #[test]
    fn versions_join_both_rates_and_keep_the_newest_and_most_used() {
        let rate = |version_code, rate_7d, users| PlayVersionRate {
            version_code,
            rate_7d: Some(rate_7d),
            users: Some(users),
        };
        let mut crash: Vec<_> = (100..130)
            .map(|code| rate(code, 0.001, code * 10))
            .collect();
        crash.push(rate(145, 0.02, 5));

        let versions = merge_versions(crash, Some(2_580), vec![rate(129, 0.003, 1_290)], None);

        assert_eq!(versions.len(), MAX_VERSIONS);
        assert_eq!(
            (versions[0].version_code, versions[0].crash_rate),
            (145, Some(0.02))
        );
        assert_eq!(
            versions[1],
            StoreVersionVitals {
                version_code: 129,
                version_name: None,
                crash_rate: Some(0.001),
                anr_rate: Some(0.003),
                users: Some(1_290),
                share: Some(0.5),
            }
        );
        assert_eq!(versions.last().unwrap().version_code, 111);
    }

    #[test]
    fn versions_are_kept_with_the_vitals_and_older_rows_still_read() {
        let vital = play_vital(StoreVitalKind::CrashRate, &[], PLAY_CRASH_THRESHOLD);
        let raw = serde_json::to_string(&stored_vitals(
            vec![vital.clone(), vital.clone()],
            Some(Vec::new()),
        ))
        .unwrap();
        let stored: Vec<StoredVital> = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored[0].vital, vital);
        assert_eq!(stored[0].versions, Some(Vec::new()));
        assert_eq!(stored[1].versions, None);

        let old: Vec<StoredVital> = serde_json::from_str(
            r#"[{"kind":"crash_rate","value":0.004,"unit":"ratio","threshold":0.0109,
                 "points":[{"label":"2026-12-21","value":0.004}]}]"#,
        )
        .unwrap();
        assert_eq!(old[0].vital.value, Some(0.004));
        assert_eq!(old[0].versions, None);
    }

    #[tokio::test]
    async fn issues_name_their_versions_and_call_an_anr_an_anr() {
        let pool = pool().await;
        for statement in [
            "UPDATE builds SET version_code = 141, version_name = '2.4.0-build' WHERE id = 'b1'",
            "UPDATE builds SET version_code = 145, version_name = '2.5.0' WHERE id = 'b2'",
            "UPDATE releases SET version_code = 141, version_name = '2.4.0' WHERE id = 'r1'",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let names = version_names(&pool, "p1").await.unwrap();

        let issue = play_issue(
            PlayErrorIssue {
                kind: "APPLICATION_NOT_RESPONDING".to_string(),
                cause: "Input dispatching timed out".to_string(),
                location: "MainActivity".to_string(),
                reports: 10,
                users: 9,
                first_version_code: Some(141),
                last_version_code: Some(150),
                last_report_time: None,
                url: None,
            },
            &names,
        );

        assert_eq!(names.get(&145).map(String::as_str), Some("2.5.0"));
        assert_eq!(issue.kind, "anr");
        assert_eq!(
            issue.first_version,
            Some(StoreAppVersion {
                version_code: 141,
                version_name: Some("2.4.0".to_string())
            })
        );
        assert_eq!(
            issue.last_version,
            Some(StoreAppVersion {
                version_code: 150,
                version_name: None
            })
        );
    }

    /// Apple's own shape: each device group with a typical and a slowest-10%
    /// dataset, in an order that puts the wrong ones last.
    #[test]
    fn xcode_metrics_never_show_the_slowest_iphones_or_ipads_as_the_typical_iphone() {
        let dataset = |device: &str, percentile: &str, value: f64| {
            serde_json::json!({
                "filterCriteria": {
                    "percentile": percentile,
                    "device": device,
                    "deviceMarketingName": "",
                },
                "points": [{"version": "1.4", "value": value, "goal": "good"}],
            })
        };
        let launch = |datasets: Vec<Value>| {
            serde_json::json!({"productData": [{
                "platform": "iOS",
                "metricCategories": [{"identifier": "LAUNCH", "metrics": [{
                    "identifier": "launchTime",
                    "unit": {"identifier": "ms", "displayName": "ms"},
                    "datasets": datasets,
                }]}],
            }]})
        };
        let ipad_first = launch(vec![
            dataset("all_ipads", "percentile.fifty", 500.0),
            dataset("iPhone15,2", "percentile.fifty", 700.0),
            dataset("all_iphones", "percentile.ninety", 2014.3),
            dataset("all_iphones", "percentile.fifty", 997.8),
            dataset("all_ipads", "percentile.ninety", 1500.0),
        ]);
        assert_eq!(parse_xcode_metrics(&ipad_first)[0].value, Some(997.8));

        let ipad_only = launch(vec![
            dataset("all_ipads", "percentile.fifty", 500.0),
            dataset("all_ipads", "percentile.ninety", 1500.0),
        ]);
        assert_eq!(parse_xcode_metrics(&ipad_only)[0].value, Some(500.0));

        let only_slowest = launch(vec![dataset("all_iphones", "percentile.ninety", 2014.3)]);
        assert!(parse_xcode_metrics(&only_slowest).is_empty());
    }

    #[test]
    fn xcode_metrics_pick_the_typical_all_iphones_dataset() {
        let document = serde_json::json!({
            "productData": [{
                "platform": "iOS",
                "metricCategories": [
                    {"identifier": "HANG", "metrics": [{
                        "identifier": "hangRate",
                        "unit": {"identifier": "s/hr", "displayName": "s/hr"},
                        "datasets": [
                            {"filterCriteria": {"device": "iPhone15,2", "percentile": "percentile.fifty"},
                             "points": [{"version": "2.3", "value": 9.0}]},
                            {"filterCriteria": {"device": "all_iPhones", "percentile": "percentile.fifty"},
                             "points": [{"version": "2.3", "value": 4.2}, {"version": "2.4", "value": 3.1}]},
                        ]
                    }]},
                    {"identifier": "LAUNCH", "metrics": [{
                        "identifier": "launchTime",
                        "unit": {"identifier": "ms", "displayName": "ms"},
                        "datasets": [{"filterCriteria": {"device": "all_iPhones", "percentile": "percentile.fifty"},
                                      "points": [{"version": "2.4", "value": 640.0}]}]
                    }]}
                ]
            }]
        });

        let vitals = parse_xcode_metrics(&document);

        assert_eq!(vitals.len(), 2);
        assert_eq!(vitals[0].kind, StoreVitalKind::HangRate);
        assert_eq!(vitals[0].value, Some(3.1));
        assert_eq!(vitals[0].unit, "s/hr");
        assert_eq!(vitals[0].points.len(), 2);
        assert_eq!(vitals[1].kind, StoreVitalKind::LaunchTime);
        assert_eq!(vitals[1].value, Some(640.0));
        assert!(parse_xcode_metrics(&serde_json::json!({})).is_empty());
    }
}

#[cfg(test)]
mod refresh_tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    /// A project with `apps` due Google Play apps, the first one due longest.
    async fn pool(apps: usize) -> SqlitePool {
        let pool = crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'android', 0, 0)",
        ])
        .await;
        for app in 0..apps {
            sqlx::query(
                "INSERT INTO store_app_vitals \
                   (project_id, store, app_identifier, pipeline_id, next_refresh_at) \
                 VALUES ('p1', 'google_play', ?1, 'pl1', ?2)",
            )
            .bind(format!("app{app}"))
            .bind(app as i64)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    fn numbers() -> StoreRead {
        StoreRead {
            vitals: Vec::new(),
            versions: None,
            issues: Vec::new(),
            asc_app_id: None,
        }
    }

    /// The apps with numbers, and those with an error.
    async fn outcome(pool: &SqlitePool) -> (i64, Vec<(String, String)>) {
        let read = sqlx::query_scalar(
            "SELECT COUNT(*) FROM store_app_vitals WHERE refreshed_at IS NOT NULL",
        );
        let failed = sqlx::query_as(
            "SELECT app_identifier, error FROM store_app_vitals WHERE error IS NOT NULL \
             ORDER BY next_refresh_at, app_identifier",
        );
        (
            read.fetch_one(pool).await.unwrap(),
            failed.fetch_all(pool).await.unwrap(),
        )
    }

    #[tokio::test]
    async fn one_app_that_hangs_fails_or_panics_holds_back_none_of_the_others() {
        let pool = pool(30).await;
        let running = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let others = Arc::new(tokio::sync::Semaphore::new(0));
        let read = |row: DueRow| {
            let (running, others) = (Arc::clone(&running), Arc::clone(&others));
            async move {
                let (now, most) = &*running;
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                now.fetch_sub(1, Ordering::SeqCst);
                match row.app_identifier.as_str() {
                    // Answers only once every other app was read.
                    "app0" => drop(others.acquire_many(29).await?),
                    "app1" => {
                        others.add_permits(1);
                        anyhow::bail!("no access");
                    }
                    "app2" => {
                        others.add_permits(1);
                        panic!("a bug in reading app2");
                    }
                    _ => others.add_permits(1),
                }
                Ok(numbers())
            }
        };
        tokio::time::timeout(Duration::from_secs(30), refresh_due(&pool, read, |_, _| ()))
            .await
            .expect("the app that hangs held back the others")
            .unwrap();

        let (read, failed) = outcome(&pool).await;
        assert_eq!(read, 28);
        assert_eq!(failed.len(), 2);
        assert_eq!(failed[0], ("app1".to_string(), "no access".to_string()));
        assert_eq!(failed[1].0, "app2");
        assert!(running.1.load(Ordering::SeqCst) <= APPS_AT_ONCE);
    }

    #[tokio::test]
    async fn a_stop_half_way_leaves_the_apps_not_started_due() {
        let pool = pool(20).await;
        let started = Arc::new(AtomicUsize::new(0));
        let read = |_| {
            let started = Arc::clone(&started);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                std::future::pending().await
            }
        };
        tokio::select! {
            _ = refresh_due(&pool, read, |_, _| ()) => unreachable!("no app answers"),
            () = async {
                while started.load(Ordering::SeqCst) < APPS_AT_ONCE {
                    tokio::task::yield_now().await;
                }
            } => {}
        }

        let now = now_unix();
        let due = claim_apps(&pool, now, 100, std::iter::empty()).await;
        assert_eq!(due.unwrap().len(), 20 - APPS_AT_ONCE);
        // The others follow once their claim runs out.
        let due = claim_apps(&pool, now + 2 * CLAIM_SECS, 100, std::iter::empty()).await;
        assert_eq!(due.unwrap().len(), 20);
    }

    #[tokio::test]
    async fn an_app_asked_for_during_its_read_is_read_again_after_it() {
        let pool = pool(1).await;
        let reads = Arc::new(AtomicUsize::new(0));
        let running = Arc::new(AtomicBool::new(false));
        let read = |_| {
            let (pool, reads, running) = (pool.clone(), Arc::clone(&reads), Arc::clone(&running));
            async move {
                assert!(!running.swap(true, Ordering::SeqCst), "read twice at once");
                if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                    sqlx::query("UPDATE store_app_vitals SET next_refresh_at = 0")
                        .execute(&pool)
                        .await?;
                    MONITOR_WAKE.notify_one();
                    for _ in 0..100 {
                        tokio::task::yield_now().await;
                    }
                }
                running.store(false, Ordering::SeqCst);
                Ok(numbers())
            }
        };
        refresh_due(&pool, read, |_, _| ()).await.unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert_eq!(outcome(&pool).await, (1, Vec::new()));
    }

    #[test]
    fn service_accounts_of_one_cloud_project_share_their_quota() {
        let account = |email: &str| {
            let key = serde_json::json!({ "client_email": email, "private_key": "" });
            reporting_account(&key.to_string()).unwrap()
        };
        let one = account("ci@shop.iam.gserviceaccount.com");
        assert_eq!(one, account("play@shop.iam.gserviceaccount.com"));
        assert_ne!(one, account("ci@other.iam.gserviceaccount.com"));
        assert!(Arc::ptr_eq(
            &pace(&one, REPORTING_CALLS),
            &pace(&one, REPORTING_CALLS)
        ));
    }
}
