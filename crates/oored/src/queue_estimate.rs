//! A queued build's place in line, in words people can use: how many builds
//! a runner takes first and about how long that takes.

use std::collections::HashMap;

use oore_contract::BuildQueueEstimate;
use sqlx::{Row, SqlitePool};

/// Recent successful builds per pipeline that the median uses.
const HISTORY: i64 = 20;

/// The durations of a pipeline's newest successful builds. The `+` keeps
/// SQLite from starting at the status, which reads every successful build of
/// the instance, once per pipeline in the queue.
const RECENT_DURATIONS_SQL: &str = "SELECT finished_at - started_at FROM builds \
     WHERE pipeline_id = ?1 AND +status = 'succeeded' \
       AND started_at IS NOT NULL AND finished_at IS NOT NULL \
     ORDER BY finished_at DESC LIMIT ?2";

async fn pipeline_median(
    pool: &SqlitePool,
    cache: &mut HashMap<String, Option<i64>>,
    pipeline_id: &str,
) -> Result<Option<i64>, sqlx::Error> {
    if let Some(known) = cache.get(pipeline_id) {
        return Ok(*known);
    }
    let mut durations: Vec<i64> = sqlx::query_scalar(RECENT_DURATIONS_SQL)
        .bind(pipeline_id)
        .bind(HISTORY)
        .fetch_all(pool)
        .await?;
    let value = crate::util::median_upper(&mut durations);
    cache.insert(pipeline_id.to_string(), value);
    Ok(value)
}

/// Remaining work, in seconds, of builds ahead and running, spread over the
/// online runners' build slots. `None` while no pipeline involved has a
/// finished build to learn from.
pub(crate) fn wait_seconds(
    queued_ahead: &[Option<i64>],
    running_remaining: &[Option<i64>],
    slots: i64,
) -> Option<i64> {
    let known: Vec<i64> = queued_ahead
        .iter()
        .chain(running_remaining)
        .flatten()
        .copied()
        .collect();
    if known.is_empty() && !(queued_ahead.is_empty() && running_remaining.is_empty()) {
        return None;
    }
    let total: i64 = known.iter().sum();
    Some(total / slots.max(1))
}

/// The estimate for a build that waits in the queue, or `None` for any
/// other build, including one held for approval.
pub async fn estimate(
    pool: &SqlitePool,
    build_id: &str,
    now: i64,
) -> Result<Option<BuildQueueEstimate>, sqlx::Error> {
    let Some(row) =
        sqlx::query("SELECT status, approval_state, queued_at FROM builds WHERE id = ?1")
            .bind(build_id)
            .fetch_optional(pool)
            .await?
    else {
        return Ok(None);
    };
    let status: String = row.get("status");
    let approval: Option<String> = row.get("approval_state");
    if status != "queued" || approval.as_deref() == Some("pending") {
        return Ok(None);
    }
    let queued_at: i64 = row.get("queued_at");

    let ahead = sqlx::query(
        "SELECT pipeline_id FROM builds \
         WHERE status = 'queued' AND (approval_state IS NULL OR approval_state != 'pending') \
           AND (queued_at < ?1 OR (queued_at = ?1 AND id < ?2))",
    )
    .bind(queued_at)
    .bind(build_id)
    .fetch_all(pool)
    .await?;
    let running = sqlx::query(
        "SELECT pipeline_id, started_at FROM builds WHERE status IN ('assigned', 'running')",
    )
    .fetch_all(pool)
    .await?;
    let slots: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(max_concurrent_builds), 0) FROM runners WHERE status IN ('online', 'busy')",
    )
    .fetch_one(pool)
    .await?;

    let mut cache = HashMap::new();
    let mut queued_work = Vec::with_capacity(ahead.len());
    for row in &ahead {
        let pipeline_id: Option<String> = row.get("pipeline_id");
        queued_work.push(match pipeline_id {
            Some(id) => pipeline_median(pool, &mut cache, &id).await?,
            None => None,
        });
    }
    let mut running_work = Vec::with_capacity(running.len());
    for row in &running {
        let pipeline_id: Option<String> = row.get("pipeline_id");
        let started: Option<i64> = row.get("started_at");
        let typical = match pipeline_id {
            Some(id) => pipeline_median(pool, &mut cache, &id).await?,
            None => None,
        };
        running_work.push(typical.map(|typical| {
            let elapsed = started.map_or(0, |started| now - started);
            (typical - elapsed).max(30)
        }));
    }
    // With a free slot the build is next, whatever runs elsewhere.
    let busy = ahead.len() as i64 + running.len() as i64;
    let estimated_wait_seconds = if slots > busy {
        Some(0)
    } else {
        wait_seconds(&queued_work, &running_work, slots)
    };
    Ok(Some(BuildQueueEstimate {
        ahead: ahead.len() as i64,
        running: running.len() as i64,
        estimated_wait_seconds,
    }))
}

#[cfg(test)]
mod tests {

    use crate::store::test_db::TestSql as _;

    use super::*;

    #[test]
    fn work_is_shared_by_the_slots() {
        assert_eq!(
            wait_seconds(&[Some(600), Some(300)], &[Some(120)], 2),
            Some(510)
        );
        assert_eq!(wait_seconds(&[None], &[None], 1), None);
        assert_eq!(wait_seconds(&[], &[], 1), Some(0));
        assert_eq!(wait_seconds(&[Some(60)], &[None], 0), Some(60));
    }

    async fn pool() -> SqlitePool {
        let pool = crate::store::test_db::pool().await;
        pool.exec(
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u', 'u@example.com', 'u', 'owner', 0, 0); \
             INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'u', 0, 0); \
             INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'A', 0, 0), ('pl2', 'p1', 'B', 0, 0);",
        )
        .await;
        pool
    }

    async fn add_build(
        pool: &SqlitePool,
        number: i64,
        pipeline: &str,
        status: &str,
        started_at: Option<i64>,
        finished_at: Option<i64>,
    ) {
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
               queued_at, started_at, finished_at, created_at, updated_at) \
             VALUES (?1, 'p1', ?2, ?1, ?3, 'manual', ?1, ?4, ?5, ?1, ?1)",
        )
        .bind(number)
        .bind(pipeline)
        .bind(status)
        .bind(started_at)
        .bind(finished_at)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Without the `+`, this read `idx_builds_status_started_at`: every
    /// successful build of the instance for each pipeline in the queue.
    #[tokio::test]
    async fn the_median_reads_only_its_own_pipeline() {
        let pool = pool().await;
        let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {RECENT_DURATIONS_SQL}"
        )))
        .bind("pl1")
        .bind(HISTORY)
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|row| row.get("detail"))
        .collect();
        assert!(
            plan[0].starts_with("SEARCH builds USING") && plan[0].contains("(pipeline_id=?"),
            "{plan:#?}"
        );
    }

    #[tokio::test]
    async fn the_median_is_of_the_newest_successful_builds_of_the_pipeline() {
        let pool = pool().await;
        // Five old slow builds fall outside the newest 20, which take 100 to 119 seconds.
        for number in 1..=25 {
            let took = if number <= 5 { 9_000 } else { 94 + number };
            let end = 100_000 + number * 10_000;
            add_build(
                &pool,
                number,
                "pl1",
                "succeeded",
                Some(end - took),
                Some(end),
            )
            .await;
        }
        // Newer, but failed, never started, or of another pipeline.
        add_build(&pool, 26, "pl1", "failed", Some(900_000), Some(900_001)).await;
        add_build(&pool, 27, "pl1", "succeeded", None, Some(900_002)).await;
        add_build(&pool, 28, "pl2", "succeeded", Some(900_000), Some(907_000)).await;

        let mut cache = HashMap::new();
        for _ in 0..2 {
            let median = pipeline_median(&pool, &mut cache, "pl1").await.unwrap();
            assert_eq!(median, Some(110));
        }
        assert_eq!(
            pipeline_median(&pool, &mut cache, "pl2").await.unwrap(),
            Some(7_000)
        );

        // Two builds of this pipeline are first, and there is no runner yet.
        for number in 31..=33 {
            add_build(&pool, number, "pl1", "queued", None, None).await;
        }
        let queue = estimate(&pool, "33", 0).await.unwrap().unwrap();
        assert_eq!((queue.ahead, queue.running), (2, 0));
        assert_eq!(queue.estimated_wait_seconds, Some(220));
    }
}
