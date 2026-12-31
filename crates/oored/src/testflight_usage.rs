//! What testers do with a TestFlight build: installs, sessions, crashes and
//! feedback as Apple counts them, read in the background and kept with the
//! release.

use oore_contract::TestflightUsage;
use sqlx::{FromRow, SqlitePool};
use tracing::{error, warn};

use crate::AppState;
use crate::app_store_connect::AppStoreConnect;
use crate::app_store_publish::load_credentials;
use crate::util::now_unix;

const HOUR: i64 = 60 * 60;
const DAY: i64 = 24 * HOUR;
/// Testers try a new build in its first days.
const NEW_FOR_SECS: i64 = 7 * DAY;
const READ_NEW_AFTER_SECS: i64 = HOUR;
const READ_OLD_AFTER_SECS: i64 = 6 * HOUR;
/// A TestFlight build ends after 90 days, and its numbers stop there.
const BUILD_LIVES_SECS: i64 = 90 * DAY;
const BATCH: i64 = 20;

#[derive(Debug, FromRow)]
struct DueBuild {
    release_id: String,
    pipeline_id: String,
    asc_build_id: String,
    created_at: i64,
}

async fn due_builds(pool: &SqlitePool, now: i64) -> sqlx::Result<Vec<DueBuild>> {
    sqlx::query_as(
        "SELECT l.release_id, l.pipeline_id, l.asc_build_id, l.created_at \
         FROM app_store_release_links l JOIN releases r ON r.id = l.release_id \
         WHERE r.track <> 'app_store' AND l.asc_build_id IS NOT NULL \
           AND l.stage IN ('beta_review', 'done') AND r.state <> 'failed' \
           AND l.created_at > ?1 AND l.beta_usage_due_at <= ?2 \
         ORDER BY l.beta_usage_due_at LIMIT ?3",
    )
    .bind(now - BUILD_LIVES_SECS)
    .bind(now)
    .bind(BATCH)
    .fetch_all(pool)
    .await
}

/// Keep what a read found. One that failed or found nothing leaves the last
/// numbers, which say when they were read.
async fn record(
    pool: &SqlitePool,
    build: &DueBuild,
    usage: Option<&TestflightUsage>,
    now: i64,
) -> sqlx::Result<()> {
    let next = if now - build.created_at < NEW_FOR_SECS {
        READ_NEW_AFTER_SECS
    } else {
        READ_OLD_AFTER_SECS
    };
    sqlx::query(
        "UPDATE app_store_release_links \
         SET beta_usage_json = COALESCE(?1, beta_usage_json), beta_usage_due_at = ?2 \
         WHERE release_id = ?3",
    )
    .bind(usage.and_then(|usage| serde_json::to_string(usage).ok()))
    .bind(now + next)
    .bind(&build.release_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn read(
    state: &AppState,
    http: &reqwest::Client,
    build: &DueBuild,
) -> anyhow::Result<Option<TestflightUsage>> {
    let creds = load_credentials(state, &build.pipeline_id).await?;
    AppStoreConnect::new(http, &creds, &state.db)
        .beta_build_usage(&build.asc_build_id, now_unix())
        .await
        .map_err(|error| anyhow::anyhow!(error.0))
}

/// One pass over the TestFlight builds whose numbers are due.
pub(crate) async fn refresh_due(state: &AppState, http: &reqwest::Client) {
    let builds = match due_builds(&state.db, now_unix()).await {
        Ok(builds) => builds,
        Err(error) => {
            error!(%error, "failed to load TestFlight builds to read");
            return;
        }
    };
    for build in builds {
        let usage = read(state, http, &build).await.unwrap_or_else(|error| {
            warn!(%error, release_id = %build.release_id, "TestFlight usage read failed");
            None
        });
        if let Err(error) = record(&state.db, &build, usage.as_ref(), now_unix()).await {
            error!(%error, release_id = %build.release_id, "failed to keep TestFlight usage");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 100 * DAY;

    async fn pool() -> SqlitePool {
        let link = |id: &str, stage: &str, build: &str, age: i64| {
            format!(
                "INSERT INTO app_store_release_links (release_id, pipeline_id, bundle_id, version, \
                 build_number, config, stage, asc_build_id, next_poll_at, created_at, updated_at) \
                 VALUES ('{id}', 'pl1', 'com.shop', '1.0', '1', '{{}}', '{stage}', {build}, 0, {at}, {at})",
                at = NOW - age
            )
        };
        let links = [
            link("testers", "done", "'b-testers'", DAY),
            link("review", "beta_review", "'b-review'", DAY),
            link("processing", "awaiting_build", "'b-processing'", DAY),
            link("unlisted", "done", "NULL", DAY),
            link("store", "done", "'b-store'", DAY),
            link("ended", "done", "'b-ended'", 91 * DAY),
            link("old", "done", "'b-old'", 30 * DAY),
        ];
        let pool = crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'ios', 0, 0)",
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
             queued_at, created_at, updated_at) \
             VALUES ('b1', 'p1', 'pl1', 1, 'succeeded', 'manual', 0, 0, 0)",
            "INSERT INTO releases (id, project_id, build_id, store, track, state, created_at, updated_at) \
             VALUES ('testers', 'p1', 'b1', 'app_store', 'QA', 'complete', 1, 1), \
             ('review', 'p1', 'b1', 'app_store', 'QA', 'in_review', 1, 1), \
             ('processing', 'p1', 'b1', 'app_store', 'QA', 'processing', 1, 1), \
             ('unlisted', 'p1', 'b1', 'app_store', 'QA', 'complete', 1, 1), \
             ('store', 'p1', 'b1', 'app_store', 'app_store', 'complete', 1, 1), \
             ('ended', 'p1', 'b1', 'app_store', 'QA', 'complete', 1, 1), \
             ('old', 'p1', 'b1', 'app_store', 'QA', 'complete', 1, 1)",
        ])
        .await;
        for link in links {
            sqlx::query(sqlx::AssertSqlSafe(link))
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    async fn due(pool: &SqlitePool, now: i64) -> Vec<String> {
        let mut ids: Vec<String> = due_builds(pool, now)
            .await
            .unwrap()
            .into_iter()
            .map(|build| build.release_id)
            .collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn only_builds_testers_can_have_are_read() {
        assert_eq!(due(&pool().await, NOW).await, ["old", "review", "testers"]);
    }

    #[tokio::test]
    async fn a_new_build_is_read_more_often_and_a_failed_read_keeps_the_numbers() {
        let pool = pool().await;
        let usage = TestflightUsage {
            installs: 18,
            invites: 25,
            sessions: 214,
            crashes: 1,
            feedback: 2,
            read_at: NOW,
        };
        for build in due_builds(&pool, NOW).await.unwrap() {
            record(&pool, &build, Some(&usage), NOW).await.unwrap();
        }
        assert!(due(&pool, NOW + HOUR - 1).await.is_empty());
        assert_eq!(due(&pool, NOW + HOUR).await, ["review", "testers"]);

        for build in due_builds(&pool, NOW + HOUR).await.unwrap() {
            record(&pool, &build, None, NOW + HOUR).await.unwrap();
        }
        assert_eq!(
            due(&pool, NOW + 6 * HOUR).await,
            ["old", "review", "testers"]
        );
        let release = crate::releases::load_release(&pool, "testers")
            .await
            .unwrap();
        assert_eq!(release.testflight_usage, Some(usage));
        let store = crate::releases::load_release(&pool, "store").await.unwrap();
        assert_eq!(store.testflight_usage, None);
    }
}
