//! Trends across builds for Insights: tests that fail and then pass on the
//! same commit, and steps that got slower.

use crate::util::bad_request;
use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use oore_contract::{BuildTrendsResponse, FlakyTest, SlowerStep, StepResult};
use serde::Deserialize;
use sqlx::{QueryBuilder, Row, Sqlite, SqlitePool};

use crate::AppState;
use crate::extractors::AuthUser;
use crate::util::{map_store_error, now_unix};

use crate::util::ApiResult;

const DAY: i64 = 86_400;
const WINDOWS: [i64; 4] = [7, 14, 30, 90];
const MAX_FLAKY: usize = 20;
const MAX_SLOWER: usize = 10;
/// Succeeded builds each half of the window needs before a step's median
/// counts.
const MIN_BUILDS_PER_HALF: usize = 3;
/// A step is slower when its median grew by at least this share...
const MIN_GROWTH: f64 = 0.25;
/// ...and by at least this many seconds.
const MIN_GROWTH_SECONDS: i64 = 30;
const MAX_BUILDS_SCANNED: i64 = 5_000;

#[derive(Debug, Deserialize)]
pub struct BuildTrendsQuery {
    pub days: Option<i64>,
}

/// `GET /v1/builds/trends`
pub async fn get_build_trends(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<BuildTrendsQuery>,
) -> ApiResult<BuildTrendsResponse> {
    let days = params.days.unwrap_or(30);
    if !WINDOWS.contains(&days) {
        return Err(bad_request("invalid_input", "days must be 7, 14, 30 or 90"));
    }
    let privileged = auth.0.role == "owner" || auth.0.role == "admin";
    let member = (!privileged).then_some(auth.0.user_id.as_str());
    load_build_trends(&state.db, member, days, now_unix())
        .await
        .map(Json)
        .map_err(map_store_error("Failed to load build trends"))
}

pub(crate) async fn load_build_trends(
    pool: &SqlitePool,
    member_user_id: Option<&str>,
    days: i64,
    now: i64,
) -> sqlx::Result<BuildTrendsResponse> {
    let since = now - days * DAY;
    Ok(BuildTrendsResponse {
        window_days: days,
        flaky_tests: flaky_tests(pool, member_user_id, since).await?,
        slower_steps: slower_steps(pool, member_user_id, since, now).await?,
    })
}

fn flaky_tests_query(member_user_id: Option<&str>, since: i64) -> QueryBuilder<Sqlite> {
    // A rerun is newer than the failure it follows, so the window holds both.
    // Read it once: looking reruns up in `builds` walks the whole pipeline for
    // every failure. The CROSS JOIN keeps SQLite from starting at the failures.
    let mut query = QueryBuilder::<Sqlite>::new(
        "WITH recent AS MATERIALIZED ( \
           SELECT b.rowid AS seq, b.id, b.project_id, b.pipeline_id, b.commit_sha, \
                  b.build_number, b.created_at \
           FROM builds b \
           WHERE EXISTS (SELECT 1 FROM build_test_summaries s WHERE s.build_id = b.id) \
           AND b.commit_sha IS NOT NULL AND b.created_at >= ",
    );
    query.push_bind(since);
    crate::project_rbac::push_visible_projects(&mut query, "b.project_id", member_user_id);
    query.push(
        ") SELECT f.test_key, f.suite, f.name, b.project_id, pr.name AS project_name, \
         b.pipeline_id, pl.name AS pipeline_name, b.id AS failed_id, \
         b.build_number AS failed_number, p.id AS passed_id, \
         p.build_number AS passed_number, p.created_at AS passed_at \
         FROM recent b \
         CROSS JOIN build_test_failures f ON f.build_id = b.id \
         JOIN builds p ON p.id = ( \
           SELECT b2.id FROM recent b2 \
           WHERE b2.pipeline_id = b.pipeline_id AND b2.commit_sha = b.commit_sha \
           AND b2.created_at > b.created_at \
           AND NOT EXISTS (SELECT 1 FROM build_test_failures f2 \
                           WHERE f2.build_id = b2.id AND f2.test_key = f.test_key) \
           ORDER BY b2.created_at, b2.seq LIMIT 1) \
         LEFT JOIN projects pr ON pr.id = b.project_id \
         LEFT JOIN pipelines pl ON pl.id = b.pipeline_id \
         ORDER BY b.created_at, b.id",
    );
    query
}

async fn flaky_tests(
    pool: &SqlitePool,
    member_user_id: Option<&str>,
    since: i64,
) -> sqlx::Result<Vec<FlakyTest>> {
    let rows = flaky_tests_query(member_user_id, since)
        .build()
        .fetch_all(pool)
        .await?;

    let mut by_test: HashMap<(String, String), FlakyTest> = HashMap::new();
    for row in rows {
        let pipeline_id: String = row.get("pipeline_id");
        let key = (pipeline_id.clone(), row.get::<String, _>("test_key"));
        let entry = by_test.entry(key).or_insert_with(|| FlakyTest {
            project_id: row.get("project_id"),
            project_name: row
                .get::<Option<String>, _>("project_name")
                .unwrap_or_default(),
            pipeline_id,
            pipeline_name: row
                .get::<Option<String>, _>("pipeline_name")
                .unwrap_or_default(),
            suite: row.get("suite"),
            name: row.get("name"),
            occurrences: 0,
            failed_build_id: String::new(),
            failed_build_number: 0,
            passed_build_id: String::new(),
            passed_build_number: 0,
            last_seen_at: 0,
        });
        entry.occurrences += 1;
        // Rows come oldest first, so the last pair is the latest.
        entry.failed_build_id = row.get("failed_id");
        entry.failed_build_number = row.get("failed_number");
        entry.passed_build_id = row.get("passed_id");
        entry.passed_build_number = row.get("passed_number");
        entry.last_seen_at = row.get("passed_at");
    }
    let mut flaky: Vec<FlakyTest> = by_test.into_values().collect();
    flaky.sort_by(|a, b| {
        b.occurrences
            .cmp(&a.occurrences)
            .then(b.last_seen_at.cmp(&a.last_seen_at))
            // Tests that failed in the same builds tie. Keep their order fixed.
            .then_with(|| (&a.suite, &a.name).cmp(&(&b.suite, &b.name)))
            .then_with(|| a.pipeline_id.cmp(&b.pipeline_id))
    });
    flaky.truncate(MAX_FLAKY);
    Ok(flaky)
}

fn median(values: &mut [i64]) -> i64 {
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2
    } else {
        values[mid]
    }
}

#[derive(Default)]
struct StepTimes {
    project_id: String,
    project_name: String,
    pipeline_name: String,
    before: Vec<i64>,
    after: Vec<i64>,
}

fn slower_steps_query(member_user_id: Option<&str>, since: i64) -> QueryBuilder<Sqlite> {
    // `+b.status` keeps SQLite off the status indexes, which hold every build
    // that ever succeeded, and on the one for `finished_at`.
    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT b.project_id, pr.name AS project_name, b.pipeline_id, pl.name AS pipeline_name, \
         b.finished_at, b.step_results \
         FROM builds b \
         LEFT JOIN projects pr ON pr.id = b.project_id \
         LEFT JOIN pipelines pl ON pl.id = b.pipeline_id \
         WHERE +b.status = 'succeeded' AND b.step_results IS NOT NULL AND b.finished_at >= ",
    );
    query.push_bind(since);
    crate::project_rbac::push_visible_projects(&mut query, "b.project_id", member_user_id);
    // Builds that finished in the same second need a fixed order at the limit.
    query.push(" ORDER BY b.finished_at DESC, b.started_at, b.rowid LIMIT ");
    query.push_bind(MAX_BUILDS_SCANNED);
    query
}

async fn slower_steps(
    pool: &SqlitePool,
    member_user_id: Option<&str>,
    since: i64,
    now: i64,
) -> sqlx::Result<Vec<SlowerStep>> {
    let midpoint = since + (now - since) / 2;
    let rows = slower_steps_query(member_user_id, since)
        .build()
        .fetch_all(pool)
        .await?;

    let mut times: HashMap<(String, String), StepTimes> = HashMap::new();
    for row in rows {
        let Ok(steps) =
            serde_json::from_str::<Vec<StepResult>>(&row.get::<String, _>("step_results"))
        else {
            continue;
        };
        let finished_at: i64 = row.get("finished_at");
        let pipeline_id: String = row.get("pipeline_id");
        for step in steps.into_iter().filter(|step| step.status == "succeeded") {
            let entry = times
                .entry((pipeline_id.clone(), step.name))
                .or_insert_with(|| StepTimes {
                    project_id: row.get("project_id"),
                    project_name: row
                        .get::<Option<String>, _>("project_name")
                        .unwrap_or_default(),
                    pipeline_name: row
                        .get::<Option<String>, _>("pipeline_name")
                        .unwrap_or_default(),
                    ..StepTimes::default()
                });
            let seconds = step.duration_ms / 1000;
            if finished_at < midpoint {
                entry.before.push(seconds);
            } else {
                entry.after.push(seconds);
            }
        }
    }
    let mut slower: Vec<SlowerStep> = times
        .into_iter()
        .filter_map(|((pipeline_id, step), mut times)| {
            if times.before.len() < MIN_BUILDS_PER_HALF || times.after.len() < MIN_BUILDS_PER_HALF {
                return None;
            }
            let before = median(&mut times.before);
            let after = median(&mut times.after);
            let grew = after - before;
            #[allow(clippy::cast_precision_loss)]
            let enough = grew >= MIN_GROWTH_SECONDS && grew as f64 >= before as f64 * MIN_GROWTH;
            enough.then(|| SlowerStep {
                project_id: times.project_id,
                project_name: times.project_name,
                pipeline_id,
                pipeline_name: times.pipeline_name,
                step,
                before_seconds: before,
                after_seconds: after,
                builds: i64::try_from(times.before.len() + times.after.len()).unwrap_or(i64::MAX),
            })
        })
        .collect();
    slower.sort_by(|a, b| {
        (b.after_seconds - b.before_seconds)
            .cmp(&(a.after_seconds - a.before_seconds))
            .then_with(|| a.step.cmp(&b.step))
            .then_with(|| a.pipeline_id.cmp(&b.pipeline_id))
    });
    slower.truncate(MAX_SLOWER);
    Ok(slower)
}

#[cfg(test)]
mod tests {

    use crate::store::test_db::TestSql as _;

    use super::*;

    const NOW: i64 = 1_760_000_000;

    async fn pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u2', 'dev@example.com', 'sub2', 'developer', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'android', 0, 0)",
        ])
        .await
    }

    async fn build(pool: &SqlitePool, number: i64, sha: &str, status: &str, ago: i64, steps: &str) {
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
             commit_sha, queued_at, finished_at, step_results, created_at, updated_at) \
             VALUES (?1, 'p1', 'pl1', ?2, ?3, 'manual', ?4, ?5, ?5, ?6, ?5, ?5)",
        )
        .bind(format!("b{number}"))
        .bind(number)
        .bind(status)
        .bind(sha)
        .bind(NOW - ago)
        .bind(steps)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO build_test_summaries (build_id, pipeline_id, created_at, updated_at) \
             VALUES (?1, 'pl1', 0, 0)",
        )
        .bind(format!("b{number}"))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn failure(pool: &SqlitePool, number: i64, key: &str) {
        sqlx::query(
            "INSERT INTO build_test_failures (build_id, test_key, suite, name, step) \
             VALUES (?1, ?2, 'checkout_test.dart', ?2, 'Test')",
        )
        .bind(format!("b{number}"))
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    }

    fn steps(build_seconds: i64) -> String {
        serde_json::json!([{
            "name": "Build", "status": "succeeded", "started_at": 0, "finished_at": 0,
            "duration_ms": build_seconds * 1000
        }])
        .to_string()
    }

    #[tokio::test]
    async fn a_test_that_passes_on_the_same_commit_is_flaky() {
        let pool = pool().await;
        build(&pool, 1, "abc", "failed", 3 * DAY, "[]").await;
        failure(&pool, 1, "pays with card").await;
        failure(&pool, 1, "real failure").await;
        build(&pool, 2, "abc", "failed", 3 * DAY - 600, "[]").await;
        failure(&pool, 2, "real failure").await;
        // Another commit fixing a real failure is not flakiness.
        build(&pool, 3, "def", "succeeded", DAY, "[]").await;
        let trends = load_build_trends(&pool, None, 30, NOW).await.unwrap();
        assert_eq!(trends.flaky_tests.len(), 1);
        let flaky = &trends.flaky_tests[0];
        assert_eq!(flaky.name, "pays with card");
        assert_eq!(
            (flaky.failed_build_number, flaky.passed_build_number),
            (1, 2)
        );
        // A member of no app sees nothing.
        let none = load_build_trends(&pool, Some("u2"), 30, NOW).await.unwrap();
        assert!(none.flaky_tests.is_empty());
    }

    #[tokio::test]
    async fn a_step_that_got_slower_is_listed() {
        let pool = pool().await;
        for n in 0..4 {
            build(
                &pool,
                10 + n,
                &format!("old{n}"),
                "succeeded",
                25 * DAY + n * 60,
                &steps(300),
            )
            .await;
            build(
                &pool,
                20 + n,
                &format!("new{n}"),
                "succeeded",
                2 * DAY + n * 60,
                &steps(480),
            )
            .await;
        }
        let trends = load_build_trends(&pool, None, 30, NOW).await.unwrap();
        assert_eq!(trends.slower_steps.len(), 1);
        let step = &trends.slower_steps[0];
        assert_eq!(
            (step.before_seconds, step.after_seconds, step.builds),
            (300, 480, 8)
        );
    }

    /// Both lists come out of a hash map, and the page reads them again and
    /// again: rows that tie must not change places, nor which ones are cut.
    #[tokio::test]
    async fn rows_that_tie_keep_their_order() {
        let pool = pool().await;
        let names: Vec<String> = (0..25).map(|n| format!("row {n:02}")).collect();
        build(&pool, 1, "abc", "failed", 3 * DAY, "[]").await;
        for name in names.iter().rev() {
            failure(&pool, 1, name).await;
        }
        build(&pool, 2, "abc", "succeeded", 3 * DAY - 600, "[]").await;
        for (number, ago, seconds) in [(10, 25, 300), (20, 2, 480)] {
            let steps: Vec<_> = names
                .iter()
                .map(|name| {
                    serde_json::json!({
                        "name": name, "status": "succeeded", "started_at": 0, "finished_at": 0,
                        "duration_ms": seconds * 1000
                    })
                })
                .collect();
            let steps = serde_json::Value::from(steps).to_string();
            for n in 0..4 {
                let sha = format!("s{}", number + n);
                build(&pool, number + n, &sha, "succeeded", ago * DAY, &steps).await;
            }
        }
        let trends = load_build_trends(&pool, None, 30, NOW).await.unwrap();
        let flaky: Vec<_> = trends.flaky_tests.iter().map(|test| &test.name).collect();
        let slower: Vec<_> = trends.slower_steps.iter().map(|step| &step.step).collect();
        assert_eq!(flaky, names.iter().take(MAX_FLAKY).collect::<Vec<_>>());
        assert_eq!(slower, names.iter().take(MAX_SLOWER).collect::<Vec<_>>());
    }

    async fn rerun_pool() -> SqlitePool {
        let pool = pool().await;
        pool.exec_all(&[
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p2', 'Bank', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl2', 'p2', 'ios', 0, 0)",
            "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, \
             updated_at) VALUES ('m1', 'p1', 'u2', 'developer', 'u1', 0, 0)",
        ])
        .await;
        pool
    }

    async fn move_to_bank(pool: &SqlitePool, number: i64) {
        sqlx::query("UPDATE builds SET project_id = 'p2', pipeline_id = 'pl2' WHERE id = ?1")
            .bind(format!("b{number}"))
            .execute(pool)
            .await
            .unwrap();
    }

    /// Name, occurrences, failed build and passed build, in a fixed order.
    fn pairs(trends: &BuildTrendsResponse) -> Vec<(&str, i64, i64, i64)> {
        let mut pairs: Vec<_> = trends
            .flaky_tests
            .iter()
            .map(|t| {
                (
                    t.name.as_str(),
                    t.occurrences,
                    t.failed_build_number,
                    t.passed_build_number,
                )
            })
            .collect();
        pairs.sort_unstable();
        pairs
    }

    #[tokio::test]
    async fn reruns_pair_with_the_first_later_pass() {
        let pool = rerun_pool().await;
        // Two failures of one commit both pair with the next pass, not a later one.
        build(&pool, 1, "abc", "failed", 5000, "[]").await;
        failure(&pool, 1, "login").await;
        build(&pool, 2, "abc", "failed", 4000, "[]").await;
        failure(&pool, 2, "login").await;
        // Passes in the same second: the one stored first counts.
        build(&pool, 3, "abc", "succeeded", 3000, "[]").await;
        build(&pool, 4, "abc", "succeeded", 3000, "[]").await;
        // A pass in the same second as the failure is not a rerun of it.
        build(&pool, 5, "def", "failed", 2000, "[]").await;
        failure(&pool, 5, "same second").await;
        build(&pool, 6, "def", "succeeded", 2000, "[]").await;
        // Neither is a build that reported no tests, nor one of another pipeline.
        build(&pool, 7, "fed", "failed", 1500, "[]").await;
        failure(&pool, 7, "no later tests").await;
        build(&pool, 8, "fed", "succeeded", 1400, "[]").await;
        pool.exec("DELETE FROM build_test_summaries WHERE build_id = 'b8'")
            .await;
        build(&pool, 9, "fed", "succeeded", 1300, "[]").await;
        move_to_bank(&pool, 9).await;
        // A failure from before the window does not count.
        build(&pool, 10, "old", "failed", 7 * DAY + 60, "[]").await;
        failure(&pool, 10, "too old").await;
        build(&pool, 11, "old", "succeeded", 7 * DAY - 60, "[]").await;

        let trends = load_build_trends(&pool, None, 7, NOW).await.unwrap();
        assert_eq!(pairs(&trends), [("login", 2, 2, 3)]);
        assert_eq!(trends.flaky_tests[0].last_seen_at, NOW - 3000);
        assert_eq!(trends.flaky_tests[0].passed_build_id, "b3");
        let trends = load_build_trends(&pool, None, 14, NOW).await.unwrap();
        assert_eq!(pairs(&trends), [("login", 2, 2, 3), ("too old", 1, 10, 11)]);
    }

    #[tokio::test]
    async fn trends_stay_inside_the_apps_of_the_reader() {
        let pool = rerun_pool().await;
        for (first, bank, name) in [(1, false, "shop test"), (101, true, "bank test")] {
            build(&pool, first, "abc", "failed", 5000, "[]").await;
            failure(&pool, first, name).await;
            build(&pool, first + 1, "abc", "succeeded", 4000, "[]").await;
            for n in 0..3 {
                let (old, new) = (first + 10 + n, first + 20 + n);
                build(&pool, old, "s", "succeeded", 25 * DAY + n, &steps(300)).await;
                build(&pool, new, "s", "succeeded", 2 * DAY + n, &steps(480)).await;
            }
            if bank {
                for n in [0, 1, 10, 11, 12, 20, 21, 22] {
                    move_to_bank(&pool, first + n).await;
                }
            }
        }
        let seen = |trends: BuildTrendsResponse| {
            let mut tests: Vec<_> = trends.flaky_tests.into_iter().map(|t| t.name).collect();
            let mut apps: Vec<_> = trends
                .slower_steps
                .into_iter()
                .map(|s| s.project_name)
                .collect();
            tests.sort();
            apps.sort();
            (tests.join(","), apps.join(","))
        };
        let all = load_build_trends(&pool, None, 30, NOW).await.unwrap();
        assert_eq!(
            seen(all),
            ("bank test,shop test".into(), "Bank,Shop".into())
        );
        let member = load_build_trends(&pool, Some("u2"), 30, NOW).await.unwrap();
        assert_eq!(seen(member), ("shop test".into(), "Shop".into()));
        // A token for Bank narrows an owner to it and leaves the member of Shop nothing.
        let limited = |user: Option<&'static str>| {
            let grant = crate::session::TokenGrant {
                id: "t".into(),
                name: "t".into(),
                abilities: vec![],
                project_ids: vec!["p2".into()],
                approval_abilities: vec![],
                abilities_chosen: true,
                mcp_only: false,
            };
            let pool = pool.clone();
            crate::session::scope_request(Some(Arc::new(grant)), Arc::default(), async move {
                load_build_trends(&pool, user, 30, NOW).await.unwrap()
            })
        };
        assert_eq!(
            seen(limited(None).await),
            ("bank test".into(), "Bank".into())
        );
        assert_eq!(
            seen(limited(Some("u2")).await),
            (String::new(), String::new())
        );
    }

    #[tokio::test]
    async fn trends_search_the_window_by_time_and_look_up_the_rest() {
        let pool = pool().await;
        for (query, window) in [
            (
                flaky_tests_query as fn(_, _) -> _,
                "SEARCH b USING INDEX idx_builds_created_at (created_at>?)",
            ),
            (
                slower_steps_query,
                "SEARCH b USING INDEX idx_builds_finished_at (finished_at>?)",
            ),
        ] {
            for member in [None, Some("u2")] {
                let query: QueryBuilder<Sqlite> = query(member, 0);
                let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "EXPLAIN QUERY PLAN {}",
                    query.sql().as_str()
                )))
                .fetch_all(&pool)
                .await
                .unwrap()
                .iter()
                .map(|row| row.get("detail"))
                .collect();
                assert!(plan.iter().any(|step| step == window), "{plan:#?}");
                // The flaky query walks what it read of the window, once.
                let scans = plan.iter().filter(|step| step.starts_with("SCAN")).count();
                let read_once = plan.iter().any(|step| step == "MATERIALIZE recent");
                assert_eq!(scans, usize::from(read_once), "{plan:#?}");
            }
        }
    }
}
