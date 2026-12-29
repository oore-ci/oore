//! Who has each build of an app and how it does for them, as Crashlytics
//! counts it. A monitor reads every connected Firebase app and keeps the
//! latest answer, and each day's users for longer than Crashlytics does.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use chrono::{DateTime, Days, NaiveDate, NaiveTime, Utc};
use oore_contract::{
    CrashlyticsCrashes, CrashlyticsIssue, ProjectVersionUseResponse, ReleaseStore, StoreProblem,
    StoreVersionUse, VersionComparison, VersionIssue, VersionUse,
};
use oore_google_play::crashlytics::{
    AppReport, Crashlytics, CrashlyticsError, IssueReport, Listed, Span, VersionDays, VersionReport,
};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};
use tokio::sync::Notify;
use tracing::{error, warn};

use crate::AppState;
use crate::extractors::AuthUser;
use crate::firebase::{IOS, access_token};
use crate::project_rbac::ProjectPermission;
use crate::store_connections::require_project;
use crate::util::{ApiResult, now_unix, store_error};

const MONITOR_INTERVAL: Duration = Duration::from_secs(5 * 60);
const READ_AFTER_SECS: i64 = 30 * 60;
/// A read that runs longer than this was cut off.
const READ_LIMIT_SECS: i64 = 5 * 60;
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// The days Crashlytics remembers, today included.
const HISTORY_DAYS: u64 = 90;
/// Days a page shows.
const SHOWN_DAYS: u64 = 14;
pub(crate) const WEEK_DAYS: u64 = 7;
/// The newest versions, whose crashes are looked into.
const NEWEST: usize = 3;
const MAX_ISSUES: usize = 10;
/// The app's crashes that are kept.
const TOP_ISSUES: usize = 25;

static MONITOR_WAKE: Notify = Notify::const_new();

/// Whether an app is being read, or is next in line because someone asked.
pub(crate) fn is_reading(next_read_at: i64, reading_since: Option<i64>, now: i64) -> bool {
    next_read_at == 0 || reading_since.is_some_and(|since| since > now - READ_LIMIT_SECS)
}

/// Read what is due now.
pub(crate) fn wake() {
    MONITOR_WAKE.notify_one();
}

/// From midnight UTC, `days` days ago counting today as one.
fn last_days(now: DateTime<Utc>, days: u64) -> Span {
    Span {
        start: midnight(now.date_naive() - Days::new(days - 1)),
        end: now,
    }
}

pub(crate) fn last_week(now: DateTime<Utc>) -> Span {
    last_days(now, WEEK_DAYS)
}

fn midnight(day: NaiveDate) -> DateTime<Utc> {
    day.and_time(NaiveTime::MIN).and_utc()
}

/// Name and build. An empty pair is the whole app.
type VersionKey = (String, String);

const fn whole_app() -> VersionKey {
    (String::new(), String::new())
}

/// Orders versions as people do: 2.10.0 is newer than 2.9.0.
fn age_order(name: &str, build: &str) -> (Vec<u64>, Vec<u64>) {
    let numbers = |text: &str| {
        text.split(|c: char| !c.is_ascii_digit())
            .filter_map(|part| part.parse().ok())
            .collect()
    };
    (numbers(name), numbers(build))
}

/// One Firebase app claimed for reading.
#[derive(Debug, FromRow)]
struct DueApp {
    project_id: String,
    platform: String,
    app_id: String,
    secret: String,
}

impl DueApp {
    fn store(&self) -> ReleaseStore {
        store_of(&self.platform)
    }
}

fn store_of(platform: &str) -> ReleaseStore {
    if platform == IOS {
        ReleaseStore::AppStore
    } else {
        ReleaseStore::GooglePlay
    }
}

/// The app read longest ago, put off so that a read that never ends does not
/// hold the others up.
async fn claim_due(pool: &SqlitePool, now: i64) -> sqlx::Result<Option<DueApp>> {
    sqlx::query_as(
        "UPDATE firebase_apps SET next_read_at = ?1, reading_since = ?2 WHERE rowid = ( \
           SELECT rowid FROM firebase_apps WHERE next_read_at <= ?2 \
           ORDER BY next_read_at LIMIT 1) \
         RETURNING project_id, platform, app_id, \
           (SELECT service_account_secret FROM project_firebase f \
            WHERE f.project_id = firebase_apps.project_id) AS secret",
    )
    .bind(now + READ_AFTER_SECS)
    .bind(now)
    .fetch_optional(pool)
    .await
}

/// The builds on a store's tracks that Oore knows. Crashlytics leaves test
/// builds out of its list of versions, and these are the ones worth asking for.
struct Released {
    store: ReleaseStore,
    builds: HashSet<VersionKey>,
}

impl Released {
    fn has(&self, (name, build): &VersionKey) -> bool {
        match self.store {
            // A code is one build, whatever Play Console calls the release.
            ReleaseStore::GooglePlay => self.builds.iter().any(|(_, code)| code == build),
            ReleaseStore::AppStore => self.builds.contains(&(name.clone(), build.clone())),
        }
    }
}

async fn released(pool: &SqlitePool, app: &DueApp) -> sqlx::Result<Released> {
    let rows: Vec<VersionKey> = sqlx::query_as(
        "SELECT DISTINCT COALESCE(version_name, ''), CAST(version_code AS TEXT) FROM releases \
         WHERE project_id = ?1 AND store = ?2 AND version_code IS NOT NULL",
    )
    .bind(&app.project_id)
    .bind(app.store().to_string())
    .fetch_all(pool)
    .await?;
    Ok(Released {
        store: app.store(),
        builds: rows.into_iter().collect(),
    })
}

async fn newest_day(pool: &SqlitePool, app: &DueApp) -> sqlx::Result<Option<NaiveDate>> {
    let day: Option<String> = sqlx::query_scalar(
        "SELECT MAX(day) FROM firebase_days WHERE project_id = ?1 AND app_id = ?2",
    )
    .bind(&app.project_id)
    .bind(&app.app_id)
    .fetch_one(pool)
    .await?;
    Ok(day.and_then(|day| day.parse().ok()))
}

/// The days to read: everything the first time, then from the day before the
/// newest one kept, which had not settled when it was read.
fn unread_days(now: DateTime<Utc>, newest: Option<NaiveDate>) -> Span {
    let all = last_days(now, HISTORY_DAYS);
    match newest {
        Some(day) => Span {
            start: all.start.max(midnight(day - Days::new(1))),
            ..all
        },
        None => all,
    }
}

async fn keep_days(
    pool: &SqlitePool,
    app: &DueApp,
    days: &[(VersionKey, BTreeMap<NaiveDate, i64>)],
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    for ((name, build), users) in days {
        for (day, users) in users {
            sqlx::query(
                "INSERT INTO firebase_days (project_id, app_id, version_name, build, day, users) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT DO UPDATE SET users = excluded.users",
            )
            .bind(&app.project_id)
            .bind(&app.app_id)
            .bind(name)
            .bind(build)
            .bind(day.to_string())
            .bind(users)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await
}

/// The first day anyone used each version.
async fn first_days(
    pool: &SqlitePool,
    app: &DueApp,
) -> sqlx::Result<HashMap<VersionKey, NaiveDate>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT version_name, build, MIN(day) FROM firebase_days \
         WHERE project_id = ?1 AND app_id = ?2 AND users > 0 GROUP BY version_name, build",
    )
    .bind(&app.project_id)
    .bind(&app.app_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(name, build, day)| Some(((name, build), day.parse().ok()?)))
        .collect())
}

/// The versions people use and the released test builds among all versions,
/// newest first.
fn merge(
    in_use: Vec<VersionReport>,
    all: Vec<VersionReport>,
    released: &Released,
) -> Vec<VersionReport> {
    let known: HashSet<VersionKey> = in_use.iter().map(key).collect();
    let tests = all
        .into_iter()
        .filter(|version| released.has(&key(version)) && !known.contains(&key(version)));
    let mut versions: Vec<_> = in_use.into_iter().chain(tests).collect();
    versions.sort_by_cached_key(|version| Reverse(age_order(&version.name, &version.build)));
    versions
}

fn key(version: &VersionReport) -> VersionKey {
    (version.name.clone(), version.build.clone())
}

/// The older version most devices had, among versions counted over the same
/// days as `own`.
fn comparison(own: &VersionReport, same_days: &[VersionReport]) -> Option<VersionComparison> {
    let order = age_order(&own.name, &own.build);
    same_days
        .iter()
        .filter(|other| age_order(&other.name, &other.build) < order)
        .filter_map(|other| {
            Some(VersionComparison {
                version_name: other.name.clone(),
                build: other.build.clone(),
                devices: other.users?,
                crash_free: other.crash_free_users?,
            })
        })
        .max_by_key(|other| other.devices)
}

/// The crashes and ANRs that are new in a version. Google marks far too many
/// as fresh, so an issue counts when the version is the first it was seen in.
/// `returned` are the ones that were closed before and are back.
fn new_issues(
    version: &VersionReport,
    issues: Vec<IssueReport>,
    returned: Vec<IssueReport>,
) -> Vec<VersionIssue> {
    let full = format!("{} ({})", version.name, version.build);
    let back: HashSet<String> = returned.iter().map(|issue| issue.id.clone()).collect();
    let first_seen = issues.into_iter().filter(|issue| {
        !back.contains(&issue.id)
            && issue
                .first_seen_version
                .as_ref()
                .is_some_and(|first| *first == version.name || *first == full)
    });
    let mut new: Vec<VersionIssue> = first_seen
        .chain(returned)
        .map(|issue| VersionIssue {
            regressed: back.contains(&issue.id),
            id: issue.id,
            kind: issue.kind.as_str().to_string(),
            title: issue.title,
            subtitle: issue.subtitle,
            devices: issue.users,
            url: issue.url,
        })
        .collect();
    new.sort_by_key(|issue| Reverse(issue.devices));
    new.truncate(MAX_ISSUES);
    new
}

/// The days of test builds, which are not among the versions people use. Nothing
/// else needs them, so the read goes on without.
async fn test_days(crashlytics: &Crashlytics<'_>, span: Span) -> Vec<VersionDays> {
    crashlytics
        .all_version_days(span)
        .await
        .unwrap_or_else(|error| {
            warn!(%error, "the days of test builds could not be read");
            Vec::new()
        })
}

/// The errors the app caught. Nothing else needs them, so the read goes on
/// without.
async fn non_fatals(crashlytics: &Crashlytics<'_>, span: Span) -> Option<Vec<IssueReport>> {
    crashlytics
        .top_issues(span, Listed::NonFatals)
        .await
        .inspect_err(|error| warn!(%error, "the non-fatal errors could not be read"))
        .ok()
}

pub(crate) fn kept_issue(issue: IssueReport) -> CrashlyticsIssue {
    CrashlyticsIssue {
        id: issue.id,
        kind: issue.kind.as_str().to_string(),
        title: issue.title,
        subtitle: issue.subtitle,
        devices: issue.users,
        events: issue.events,
        first_version: issue.first_seen_version,
        last_version: issue.last_seen_version,
        last_seen_at: issue.last_seen_at.map(|at| at.timestamp()),
        url: issue.url,
    }
}

/// The crashes of an app as they are kept: by date, since what a page shows
/// moves on with the day.
#[derive(Debug, Default, Serialize, Deserialize)]
struct KeptCrashes {
    crash_free_users: Option<f64>,
    days: BTreeMap<NaiveDate, f64>,
    issues: Vec<CrashlyticsIssue>,
    /// Absent in what an older Oore kept, and when Crashlytics did not say.
    non_fatals: Option<Vec<CrashlyticsIssue>>,
}

/// The ones most devices have.
fn most_met(mut issues: Vec<IssueReport>) -> Vec<CrashlyticsIssue> {
    issues.sort_by_key(|issue| Reverse((issue.users, issue.events)));
    issues.truncate(TOP_ISSUES);
    issues.into_iter().map(kept_issue).collect()
}

impl KeptCrashes {
    fn new(
        week: AppReport,
        days: &BTreeMap<NaiveDate, AppReport>,
        issues: Vec<IssueReport>,
        non_fatals: Option<Vec<IssueReport>>,
    ) -> Self {
        Self {
            crash_free_users: week.crash_free_users,
            days: days
                .iter()
                .filter_map(|(day, of)| Some((*day, of.crash_free_users?)))
                .collect(),
            issues: most_met(issues),
            non_fatals: non_fatals.map(most_met),
        }
    }

    fn shown(self, days: &[NaiveDate]) -> CrashlyticsCrashes {
        CrashlyticsCrashes {
            crash_free_users: self.crash_free_users,
            crash_free_days: days.iter().map(|day| self.days.get(day).copied()).collect(),
            issues: self.issues,
            non_fatals: self.non_fatals,
        }
    }
}

struct Found {
    versions: Vec<VersionUse>,
    crashes: KeptCrashes,
}

async fn read(
    state: &AppState,
    http: &reqwest::Client,
    app: &DueApp,
    token: &str,
) -> anyhow::Result<Found> {
    let crashlytics = Crashlytics::new(http, token, &app.app_id);
    let now = Utc::now();
    let week = last_week(now);
    let unread = unread_days(now, newest_day(&state.db, app).await?);
    let shown = last_days(now, SHOWN_DAYS);
    let app_span = Span {
        start: unread.start.min(shown.start),
        ..unread
    };
    let (in_use, all, version_days, app_days, app_week, issues, non_fatals, test_days) = tokio::try_join!(
        crashlytics.versions(week),
        crashlytics.all_versions(week),
        crashlytics.version_days(unread),
        crashlytics.app_days(app_span),
        crashlytics.app(week),
        crashlytics.top_issues(week, Listed::CrashesAndAnrs),
        async { Ok(non_fatals(&crashlytics, week).await) },
        async { Ok(test_days(&crashlytics, shown).await) },
    )?;
    let released = released(&state.db, app).await?;
    let versions = merge(in_use, all, &released);
    let crashes = KeptCrashes::new(app_week, &app_days, issues, non_fatals);
    // The versions in use come last: they are the ones to keep of the two.
    let mut days: Vec<_> = test_days
        .into_iter()
        .map(|version| ((version.name, version.build), version.users))
        .filter(|(key, _)| released.has(key))
        .chain(
            version_days
                .into_iter()
                .map(|version| ((version.name, version.build), version.users)),
        )
        .collect();
    let everyone = app_days
        .into_iter()
        .filter_map(|(day, of)| Some((day, of.users?)))
        .collect();
    days.push((whole_app(), everyone));
    keep_days(&state.db, app, &days).await?;
    let first_days = first_days(&state.db, app).await?;

    let mut uses = Vec::with_capacity(versions.len());
    for (at, version) in versions.iter().enumerate() {
        let mut of = VersionUse {
            version_name: version.name.clone(),
            build: version.build.clone(),
            devices: version.users,
            crash_free: version.crash_free_users,
            ..VersionUse::default()
        };
        if at < NEWEST {
            let name = format!("{} ({})", version.name, version.build);
            let (issues, returned) = tokio::try_join!(
                crashlytics.issues(week, &name, Listed::CrashesAndAnrs, false),
                crashlytics.issues(week, &name, Listed::CrashesAndAnrs, true),
            )?;
            of.new_issues = Some(new_issues(version, issues, returned));
            // A version out for two days compares with two days of another.
            of.compared = match first_days.get(&key(version)).map(|day| midnight(*day)) {
                None => None,
                Some(start) if start <= week.start => comparison(version, &versions),
                Some(start) => {
                    let span = Span { start, ..week };
                    comparison(version, &crashlytics.versions(span).await?)
                }
            };
        }
        uses.push(of);
    }
    Ok(Found {
        versions: uses,
        crashes,
    })
}

/// Keep what a read found. A failed one leaves the last numbers and says why
/// they are old. The connection may have changed during the read; then the
/// app is not this one any more.
async fn record(
    pool: &SqlitePool,
    app: &DueApp,
    read: Result<Found, StoreProblem>,
    now: i64,
) -> sqlx::Result<()> {
    let (versions, crashes, error, problem) = match read {
        Ok(found) => (
            serde_json::to_string(&found.versions).ok(),
            serde_json::to_string(&found.crashes).ok(),
            None,
            None,
        ),
        Err(problem) => {
            let raw = serde_json::to_string(&problem).ok();
            (None, None, problem.detail.or(Some(problem.message)), raw)
        }
    };
    sqlx::query(
        "UPDATE firebase_apps SET versions_json = COALESCE(?1, versions_json), error = ?2, \
           problem = ?6, crashes_json = COALESCE(?7, crashes_json), reading_since = NULL, checked_at = ?3, \
           read_at = CASE WHEN ?2 IS NULL THEN ?3 ELSE read_at END \
         WHERE project_id = ?4 AND app_id = ?5",
    )
    .bind(versions)
    .bind(error)
    .bind(now)
    .bind(&app.project_id)
    .bind(&app.app_id)
    .bind(problem)
    .bind(crashes)
    .execute(pool)
    .await?;
    Ok(())
}

async fn read_due(state: &AppState, http: &reqwest::Client) -> sqlx::Result<()> {
    while let Some(app) = claim_due(&state.db, now_unix()).await? {
        state.events.store_changed(&app.project_id, true);
        let (account, token) = access_token(state, http, &app.project_id, &app.secret).await;
        let found = match token {
            Ok(token) => read(state, http, &app, &token).await,
            Err(error) => Err(error),
        };
        let found = found.map_err(|error| {
            warn!(project_id = %app.project_id, app = %app.app_id, %error, "Crashlytics could not be read");
            match error.downcast_ref::<CrashlyticsError>() {
                Some(refused) => {
                    crate::store_problem::explain_crashlytics(&app.app_id, account, refused)
                }
                None => crate::store_problem::explain("Firebase", account, &error),
            }
        });
        record(&state.db, &app, found, now_unix()).await?;
        state.events.store_changed(&app.project_id, false);
    }
    Ok(())
}

pub fn start_version_use_monitor(state: Arc<AppState>) {
    tokio::spawn(async move {
        let http = match reqwest::Client::builder().timeout(READ_TIMEOUT).build() {
            Ok(http) => http,
            Err(error) => {
                error!(%error, "version use monitor could not build its HTTP client");
                return;
            }
        };
        loop {
            if let Err(error) = read_due(&state, &http).await {
                error!(%error, "version use: failed to read what is due");
            }
            tokio::select! {
                _ = tokio::time::sleep(MONITOR_INTERVAL) => {}
                _ = MONITOR_WAKE.notified() => {}
            }
        }
    });
}

#[derive(Debug, FromRow)]
struct KeptApp {
    platform: String,
    app_id: String,
    versions_json: Option<String>,
    crashes_json: Option<String>,
    error: Option<String>,
    read_at: Option<i64>,
}

async fn load_store(
    pool: &SqlitePool,
    project_id: &str,
    app: KeptApp,
    today: NaiveDate,
) -> anyhow::Result<StoreVersionUse> {
    let dates: Vec<NaiveDate> = (0..SHOWN_DAYS)
        .rev()
        .map(|ago| today - Days::new(ago))
        .collect();
    let days: Vec<String> = dates.iter().map(NaiveDate::to_string).collect();
    let crashes = app
        .crashes_json
        .as_deref()
        .map(serde_json::from_str::<KeptCrashes>)
        .transpose()?
        .map(|kept| kept.shown(&dates));
    let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT version_name, build, day, users FROM firebase_days \
         WHERE project_id = ?1 AND app_id = ?2 AND day >= ?3",
    )
    .bind(project_id)
    .bind(&app.app_id)
    .bind(&days[0])
    .fetch_all(pool)
    .await?;
    let mut users: HashMap<VersionKey, HashMap<String, i64>> = HashMap::new();
    for (name, build, day, count) in rows {
        users.entry((name, build)).or_default().insert(day, count);
    }
    let whole = users.remove(&whole_app()).unwrap_or_default();
    let mut versions: Vec<VersionUse> = match &app.versions_json {
        Some(json) => serde_json::from_str(json)?,
        None => Vec::new(),
    };
    for version in &mut versions {
        let own = users.get(&(version.version_name.clone(), version.build.clone()));
        version.shares = days
            .iter()
            .map(|day| {
                let everyone = *whole.get(day).filter(|count| **count > 0)?;
                let share = *own?.get(day)? as f64 / everyone as f64;
                Some(share.min(1.0))
            })
            .collect();
    }
    Ok(StoreVersionUse {
        store: store_of(&app.platform),
        days,
        versions,
        crashes,
        read_at: app.read_at,
        error: app.error,
    })
}

async fn load(
    pool: &SqlitePool,
    project_id: &str,
    today: NaiveDate,
) -> anyhow::Result<ProjectVersionUseResponse> {
    let apps: Vec<KeptApp> = sqlx::query_as(
        "SELECT platform, app_id, versions_json, crashes_json, error, read_at FROM firebase_apps \
         WHERE project_id = ?1 ORDER BY platform",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    let connected = !apps.is_empty();
    let mut stores = Vec::with_capacity(apps.len());
    for app in apps {
        stores.push(load_store(pool, project_id, app, today).await?);
    }
    Ok(ProjectVersionUseResponse {
        project_id: project_id.to_string(),
        connected,
        stores,
    })
}

/// `GET /v1/projects/{project_id}/version-use`
pub async fn get_project_version_use(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> ApiResult<ProjectVersionUseResponse> {
    require_project(&state, &auth, &project_id, ProjectPermission::Read).await?;
    load(&state.db, &project_id, Utc::now().date_naive())
        .await
        .map(Json)
        .map_err(|e| store_error("Failed to load who has each version", e))
}

#[cfg(test)]
mod tests {
    use oore_google_play::crashlytics::Kind;

    use super::*;

    const TODAY: &str = "2026-12-24";

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn noon() -> DateTime<Utc> {
        "2026-12-24T12:00:00Z".parse().unwrap()
    }

    fn version(name: &str, build: &str, users: i64, crash_free: f64) -> VersionReport {
        VersionReport {
            name: name.into(),
            build: build.into(),
            users: Some(users),
            sessions: None,
            crash_free_users: Some(crash_free),
        }
    }

    fn named(name: &str, build: &str) -> VersionKey {
        (name.into(), build.into())
    }

    async fn pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'u1', 0, 0)",
            "INSERT INTO project_firebase \
             (project_id, service_account_secret, created_at, updated_at) \
             VALUES ('p1', 'PLAY_KEY', 0, 0)",
            "INSERT INTO firebase_apps (project_id, platform, app_id, next_read_at) VALUES \
             ('p1', 'android', '1:42:android:ab', 10), ('p1', 'ios', '1:42:ios:cd', 5)",
        ])
        .await
    }

    #[test]
    fn released_test_builds_join_the_versions_in_use_newest_first() {
        let found = merge(
            vec![
                version("2.9.0", "140", 900, 0.99),
                version("2.10.0", "141", 100, 0.99),
            ],
            vec![
                version("2.10.0", "141", 100, 0.99),
                version("2.11.0", "145", 4, 1.0),
                version("2.11.0", "146-debug", 1, 1.0),
            ],
            &Released {
                store: ReleaseStore::GooglePlay,
                // Play Console names a release as it likes.
                builds: HashSet::from([named("145 (2.11.0)", "145"), named("2.10.0", "141")]),
            },
        );
        let builds: Vec<_> = found.iter().map(|each| each.build.as_str()).collect();
        assert_eq!(builds, ["145", "141", "140"]);
    }

    #[test]
    fn a_version_compares_with_the_older_one_most_devices_have() {
        let versions = [
            version("2.5.0", "150", 9000, 0.5),
            version("2.4.0", "141", 1780, 0.991),
            version("2.3.1", "140", 6510, 0.996),
            version("2.3.0", "136", 900, 0.994),
        ];
        let against = comparison(&versions[1], &versions).unwrap();
        assert_eq!((against.build.as_str(), against.devices), ("140", 6510));
        assert_eq!(comparison(&versions[3], &versions), None);
    }

    fn issue(id: &str, kind: Kind) -> IssueReport {
        IssueReport {
            id: id.into(),
            title: String::new(),
            subtitle: String::new(),
            kind,
            first_seen_version: None,
            last_seen_version: None,
            last_seen_at: None,
            events: None,
            users: None,
            url: None,
        }
    }

    #[test]
    fn only_issues_first_seen_or_back_in_the_version_are_new_to_it() {
        let issue = |id: &str, first: &str, users: i64| IssueReport {
            first_seen_version: Some(first.into()),
            users: Some(users),
            ..issue(id, if id == "anr" { Kind::Anr } else { Kind::Crash })
        };
        let new = new_issues(
            &version("2.4.0", "141", 1, 1.0),
            vec![
                issue("few", "2.4.0", 3),
                issue("old", "2.3.1", 900),
                issue("back", "2.1.0", 5),
                issue("anr", "2.4.0 (141)", 9),
                issue("other build", "2.4.0 (139)", 9),
            ],
            vec![issue("back", "2.1.0", 5)],
        );
        let found: Vec<_> = new
            .iter()
            .map(|each| (each.id.as_str(), each.kind.as_str()))
            .collect();
        assert_eq!(found, [("anr", "anr"), ("back", "crash"), ("few", "crash")]);
        assert!(new.iter().all(|each| each.regressed == (each.id == "back")));
    }

    #[test]
    fn a_later_read_starts_a_day_before_the_newest_one_kept() {
        let start = |newest: Option<&str>| {
            unread_days(noon(), newest.map(day))
                .start
                .date_naive()
                .to_string()
        };
        assert_eq!(start(None), "2026-09-26");
        assert_eq!(start(Some(TODAY)), "2026-12-23");
        // The daemon was off for longer than Crashlytics remembers.
        assert_eq!(start(Some("2026-01-01")), "2026-09-26");
        assert_eq!(last_week(noon()).start, midnight(day("2026-12-18")));
    }

    #[tokio::test]
    async fn an_app_is_read_once_then_waits() {
        let pool = pool().await;
        let first = claim_due(&pool, 100).await.unwrap().unwrap();
        assert_eq!(
            (first.platform.as_str(), first.secret.as_str()),
            (IOS, "PLAY_KEY")
        );
        assert_eq!(
            claim_due(&pool, 100).await.unwrap().unwrap().platform,
            "android"
        );
        assert!(claim_due(&pool, 100).await.unwrap().is_none());
        let later = 100 + READ_AFTER_SECS;
        assert!(claim_due(&pool, later).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn shares_are_of_the_devices_that_opened_the_app_that_day() {
        let pool = pool().await;
        let app = claim_due(&pool, 5).await.unwrap().unwrap();
        let users = |days: &[(&str, i64)]| {
            days.iter()
                .map(|(date, count)| (day(date), *count))
                .collect::<BTreeMap<_, _>>()
        };
        let read = [
            (
                named("2.4.0", "141"),
                users(&[("2026-12-23", 50), (TODAY, 10)]),
            ),
            (
                whole_app(),
                users(&[("2026-12-22", 900), ("2026-12-23", 1000), (TODAY, 40)]),
            ),
        ];
        keep_days(&pool, &app, &read).await.unwrap();
        // Today went on; the newest count stays.
        keep_days(&pool, &app, &[(whole_app(), users(&[(TODAY, 100)]))])
            .await
            .unwrap();
        assert_eq!(
            first_days(&pool, &app).await.unwrap()[&named("2.4.0", "141")],
            day("2026-12-23")
        );
        assert_eq!(newest_day(&pool, &app).await.unwrap(), Some(day(TODAY)));

        let own = VersionUse {
            version_name: "2.4.0".into(),
            build: "141".into(),
            devices: Some(55),
            ..VersionUse::default()
        };
        let measured = |crash_free: f64| AppReport {
            crash_free_users: Some(crash_free),
            ..AppReport::default()
        };
        let crashes = KeptCrashes::new(
            measured(0.99),
            &BTreeMap::from([(day("2026-12-23"), measured(0.98))]),
            Vec::new(),
            Some(vec![issue("caught", Kind::NonFatal)]),
        );
        let found = Found {
            versions: vec![own],
            crashes,
        };
        record(&pool, &app, Ok(found), 70).await.unwrap();
        let refused = StoreProblem {
            code: oore_contract::StoreProblemCode::ApiOff,
            message: "Crashlytics is off".into(),
            detail: Some("The API is off".into()),
            account: None,
            fix_url: None,
        };
        record(&pool, &app, Err(refused), 90).await.unwrap();

        let loaded = load(&pool, "p1", day(TODAY)).await.unwrap();
        assert!(loaded.connected);
        let ios = loaded
            .stores
            .iter()
            .find(|each| each.store == ReleaseStore::AppStore)
            .unwrap();
        assert_eq!(ios.days.len(), 14);
        assert_eq!(ios.days[13], TODAY);
        assert_eq!(ios.versions[0].devices, Some(55));
        assert_eq!(ios.versions[0].shares[11..], [None, Some(0.05), Some(0.1)]);
        let crashes = ios.crashes.as_ref().unwrap();
        assert_eq!(crashes.crash_free_users, Some(0.99));
        assert_eq!(crashes.crash_free_days[11..], [None, Some(0.98), None]);
        assert_eq!(crashes.issues, []);
        assert_eq!(crashes.non_fatals.as_ref().unwrap()[0].kind, "non_fatal");
        assert_eq!(ios.read_at, Some(70));
        assert_eq!(ios.error.as_deref(), Some("The API is off"));

        assert!(!load(&pool, "p2", day(TODAY)).await.unwrap().connected);
    }
}
