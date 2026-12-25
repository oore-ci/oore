//! Started and finished builds of the last six months, kept in memory for the
//! numbers every open page asks for.
//!
//! Database triggers list each build whose start or outcome changed in
//! `build_history_changes`. Every read looks there first and re-reads only
//! those builds, so an answer is never older than the last commit. What is
//! kept covers all apps: callers must narrow it to what a person may see.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use oore_contract::BuildStatus;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use tokio::sync::Mutex;
use tokio_stream::StreamExt;
use tracing::warn;

use crate::AppState;
use crate::util::now_unix;

const DAY: i64 = 86_400;
/// Two windows of 90 days, and a day for the caller's UTC offset.
const KEEP_SECONDS: i64 = 181 * DAY;
/// How often the copy catches up when nobody asks for it.
const WARM_INTERVAL: Duration = Duration::from_secs(60);

const COLUMNS: &str = "SELECT id, project_id, pipeline_id, build_number, \
     COALESCE(expired_from, status) AS outcome, \
     status IN ('succeeded', 'failed', 'timed_out', 'canceled', 'expired') AS terminal, \
     started_at, finished_at, \
     started_at - COALESCE(approval_decided_at, queued_at) AS wait \
     FROM builds";

/// The start and outcome of one build.
#[derive(Clone)]
pub(crate) struct HistoryBuild {
    pub(crate) id: Box<str>,
    /// Position in [`History::projects`].
    pub(crate) project: u32,
    /// Position in [`History::pipelines`].
    pub(crate) pipeline: u32,
    pub(crate) build_number: i64,
    /// What it ended as, also after retention expired it.
    pub(crate) outcome: BuildStatus,
    /// Zero until it starts.
    pub(crate) started_at: i64,
    /// Zero until it finishes.
    pub(crate) finished_at: i64,
    pub(crate) run_seconds: Option<i64>,
    /// How long it waited for a runner. Approval time is a maintainer's wait,
    /// not the queue's.
    pub(crate) wait_seconds: i64,
}

/// Ids seen so far, each with a small number that stands for it.
#[derive(Clone, Default)]
pub(crate) struct Ids {
    numbers: HashMap<Arc<str>, u32>,
    ids: Vec<Arc<str>>,
}

impl Ids {
    fn number(&mut self, id: &str) -> u32 {
        if let Some(number) = self.numbers.get(id) {
            return *number;
        }
        let id: Arc<str> = id.into();
        let number = self.ids.len() as u32;
        self.ids.push(id.clone());
        self.numbers.insert(id, number);
        number
    }

    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    pub(crate) fn id(&self, number: u32) -> &str {
        &self.ids[number as usize]
    }

    pub(crate) fn find(&self, id: &str) -> Option<u32> {
        self.numbers.get(id).copied()
    }
}

/// Builds of every app, ordered by when they finished and then by number.
#[derive(Clone, Default)]
pub(crate) struct History {
    pub(crate) projects: Ids,
    pub(crate) pipelines: Ids,
    pub(crate) builds: Vec<HistoryBuild>,
}

impl History {
    fn push(&mut self, row: &SqliteRow) {
        let started_at = row.get::<Option<i64>, _>("started_at");
        let finished_at = row
            .get::<Option<i64>, _>("finished_at")
            .filter(|_| row.get("terminal"));
        let project = self.projects.number(row.get("project_id"));
        let pipeline = self.pipelines.number(row.get("pipeline_id"));
        self.builds.push(HistoryBuild {
            id: row.get::<&str, _>("id").into(),
            project,
            pipeline,
            build_number: row.get("build_number"),
            outcome: row
                .get::<&str, _>("outcome")
                .parse()
                .unwrap_or(BuildStatus::Expired),
            started_at: started_at.unwrap_or(0),
            finished_at: finished_at.unwrap_or(0),
            run_seconds: started_at
                .zip(finished_at)
                .map(|(start, finish)| (finish - start).max(0)),
            wait_seconds: row.get::<Option<i64>, _>("wait").unwrap_or(0).max(0),
        });
    }

    fn sort(&mut self) {
        // Nearly sorted already after a change, which this sort is quick at.
        self.builds
            .sort_by_key(|build| (build.finished_at, build.build_number));
    }
}

struct Kept {
    /// The newest change it includes and its build, or zero and no build.
    last_change: (i64, String),
    /// Builds that started and finished before this are left out.
    from: i64,
    history: Arc<History>,
}

#[derive(Default)]
pub struct BuildHistory {
    /// Held while reading, so people who ask at once wait for one read.
    kept: Mutex<Option<Kept>>,
}

impl BuildHistory {
    /// Everything committed so far, reaching back [`KEEP_SECONDS`] from `now`.
    pub(crate) async fn read(
        &self,
        pool: &SqlitePool,
        now: i64,
    ) -> Result<Arc<History>, sqlx::Error> {
        let from = now - KEEP_SECONDS;
        let mut slot = self.kept.lock().await;
        // The spare day also covers a clock that is set back a little.
        if let Some(kept) = slot.as_mut().filter(|kept| kept.from <= from + DAY)
            && catch_up(pool, kept, from).await?
        {
            return Ok(kept.history.clone());
        }
        // Free the old copy before reading a new one.
        *slot = None;
        let kept = load(pool, from).await?;
        Ok(slot.insert(kept).history.clone())
    }
}

/// Reads the history when the daemon starts and keeps up with it, so nobody
/// waits for all of it to be read: not the first to ask, nor the first after a
/// cleanup changed more builds than the list holds.
pub(crate) fn start_warming(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            if let Err(error) = state.build_history.read(&state.db, now_unix()).await {
                warn!(%error, "failed to read build history");
            }
            tokio::time::sleep(WARM_INTERVAL).await;
        }
    });
}

/// Applies the changes since the last read. False when the list no longer
/// reaches back that far.
async fn catch_up(pool: &SqlitePool, kept: &mut Kept, from: i64) -> Result<bool, sqlx::Error> {
    // The row of the last read is asked for too: it is there unless later ones
    // pushed it out, or the database was replaced by a backup.
    let changes: Vec<(i64, String)> = sqlx::query_as(
        "SELECT seq, build_id FROM build_history_changes WHERE seq >= ?1 ORDER BY seq",
    )
    .bind(kept.last_change.0)
    .fetch_all(pool)
    .await?;
    // An empty list starts at one.
    let reaches_back = match changes.first() {
        Some(change) => *change == kept.last_change || (kept.last_change.0, change.0) == (0, 1),
        None => kept.last_change.0 == 0,
    };
    if !reaches_back {
        return Ok(false);
    }
    let changed: HashSet<&str> = changes
        .iter()
        .filter(|(seq, _)| *seq > kept.last_change.0)
        .map(|(_, id)| id.as_str())
        .collect();
    let rows = if changed.is_empty() {
        Vec::new()
    } else {
        let ids = serde_json::json!(changed).to_string();
        sqlx::query(sqlx::AssertSqlSafe(changed_sql()))
            .bind(ids)
            .fetch_all(pool)
            .await?
    };

    // Nothing below waits, so a caller who hangs up leaves no half-made copy.
    let outdated = kept.from + DAY <= from;
    if outdated {
        kept.from = from;
    }
    if outdated || !changed.is_empty() {
        let history = Arc::make_mut(&mut kept.history);
        history.builds.retain(|build| {
            build.started_at.max(build.finished_at) >= kept.from && !changed.contains(&*build.id)
        });
        for row in &rows {
            history.push(row);
        }
        history.sort();
    }
    if let Some(change) = changes.last() {
        kept.last_change = change.clone();
    }
    Ok(true)
}

async fn load(pool: &SqlitePool, from: i64) -> Result<Kept, sqlx::Error> {
    // Read before the builds: a change in between is then applied twice, never
    // missed.
    let last_change =
        sqlx::query_as("SELECT seq, build_id FROM build_history_changes ORDER BY seq DESC LIMIT 1")
            .fetch_optional(pool)
            .await?
            .unwrap_or_default();
    let mut history = History::default();
    let mut rows = sqlx::query(sqlx::AssertSqlSafe(load_sql()))
        .bind(from)
        .fetch(pool);
    while let Some(row) = rows.next().await {
        history.push(&row?);
    }
    drop(rows);
    history.sort();
    history.builds.shrink_to_fit();
    Ok(Kept {
        last_change,
        from,
        history: Arc::new(history),
    })
}

fn changed_sql() -> String {
    format!("{COLUMNS} WHERE id IN (SELECT value FROM json_each(?1))")
}

fn load_sql() -> String {
    format!("{COLUMNS} WHERE finished_at >= ?1 OR started_at >= ?1")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn plan(sql: String) -> String {
        let pool = crate::store::test_db::pool().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
            .fetch_all(&pool)
            .await
            .unwrap()
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn people_who_ask_at_once_share_one_read() {
        let pool = crate::store::test_db::pool().await;
        let history = BuildHistory::default();

        let (a, b, c) = tokio::join!(
            history.read(&pool, KEEP_SECONDS),
            history.read(&pool, KEEP_SECONDS),
            history.read(&pool, KEEP_SECONDS),
        );

        let a = a.unwrap();
        assert!(Arc::ptr_eq(&a, &b.unwrap()) && Arc::ptr_eq(&a, &c.unwrap()));
    }

    #[tokio::test]
    async fn reads_search_an_index_instead_of_all_builds() {
        let load = plan(load_sql()).await;
        for index in ["idx_builds_finished_at", "idx_builds_started_at"] {
            assert!(
                load.contains(&format!("SEARCH builds USING INDEX {index}")),
                "{load}"
            );
        }
        let changed = plan(changed_sql()).await;
        assert!(changed.contains("SEARCH builds"), "{changed}");
        assert!(!changed.contains("SCAN builds"), "{changed}");
    }

    /// A migration that rebuilds `builds` drops its triggers, and one that adds
    /// a column the history reads must add it to the update trigger.
    #[tokio::test]
    async fn triggers_cover_every_column_the_history_reads() {
        let pool = crate::store::test_db::pool().await;
        let triggers: Vec<String> = sqlx::query_scalar(
            "SELECT sql FROM sqlite_schema WHERE type = 'trigger' AND tbl_name = 'builds' \
             AND sql LIKE '%INTO build_history_changes%' ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let [delete, insert, update] = &triggers[..] else {
            panic!("{triggers:#?}");
        };
        assert!(delete.contains("AFTER DELETE") && insert.contains("AFTER INSERT"));
        let words = |sql: &str| -> HashSet<String> {
            sql.split(|c: char| !c.is_alphanumeric() && c != '_')
                .map(str::to_string)
                .collect()
        };
        let (read, watched) = (words(COLUMNS), words(update.split(" ON ").next().unwrap()));
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('builds')")
                .fetch_all(&pool)
                .await
                .unwrap();
        for column in columns {
            // The id of a build never changes.
            if column != "id" && read.contains(&column) {
                assert!(watched.contains(&column), "{column} is not watched");
            }
        }
    }
}
