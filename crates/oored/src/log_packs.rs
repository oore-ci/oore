//! Where build log lines are stored, and every read of them.
//!
//! A build's lines live as rows of `build_logs` while it runs. Once it has
//! been finished for [`PACK_GRACE_SECS`], a background task moves them into
//! `build_log_packs`: gzip packs of up to [`PACK_LINES`] lines. A build has
//! its lines in one of the two places, never both: packing deletes the rows in
//! the transaction that inserts the packs, and an append to a packed build
//! first moves its lines back into rows (see [`unpack_build`]), so numbering,
//! resends and the line cap work on rows alone.
//!
//! Readers still merge both places by sequence, and read them in one
//! statement, so a pack committed between two reads can neither hide nor
//! double a line.

use std::io::{Read, Write};
use std::time::Duration;

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use oore_contract::BuildLogChunk;
use sqlx::{QueryBuilder, Row, Sqlite, SqliteConnection, SqlitePool};
use tracing::{info, warn};
use uuid::Uuid;

use crate::util::{is_terminal_build_status, now_unix};

/// Lines per pack.
const PACK_LINES: usize = 1_000;

/// How long a build must have been finished, and its newest stored line must
/// have been there, before its log is packed. A runner still sends its last
/// lines after the final status.
const PACK_GRACE_SECS: i64 = 600;

/// Builds packed in one round, and the lines after which a round ends early.
/// Each build is its own short write transaction, so appends of running
/// builds get the write lock between them.
const PACK_BUILDS_PER_ROUND: usize = 50;
const PACK_LINES_PER_ROUND: usize = 20_000;

/// Builds with stored rows looked at in one round.
const PACK_SCAN_PER_ROUND: i64 = 200;

/// Pause after a round that packed something, and after one that did not.
const PACK_BUSY_PAUSE: Duration = Duration::from_millis(500);
const PACK_IDLE_PAUSE: Duration = Duration::from_secs(30);

/// First byte of an unzipped pack.
const PACK_FORMAT: u8 = 1;

/// Set to `off` to keep logs as rows. Packs that exist are still read.
const PACKING_SWITCH: &str = "OORE_LOG_PACKING";

/// One stored log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogLine {
    pub(crate) sequence: i64,
    pub(crate) content: String,
    pub(crate) stream: String,
}

impl From<LogLine> for BuildLogChunk {
    fn from(line: LogLine) -> Self {
        BuildLogChunk {
            sequence: line.sequence,
            content: line.content,
            stream: line.stream,
        }
    }
}

fn corrupt(message: &str) -> sqlx::Error {
    sqlx::Error::Decode(format!("build log pack: {message}").into())
}

/// Format 1, before gzip: the format byte, then per line the sequence
/// (8 bytes, little endian), the stream (0 stdout, 1 stderr), the length of
/// the content in bytes (4, little endian) and the content.
fn encode_pack(lines: &[LogLine]) -> std::io::Result<Vec<u8>> {
    let size: usize = lines.iter().map(|line| line.content.len() + 13).sum();
    let mut plain = Vec::with_capacity(size + 1);
    plain.push(PACK_FORMAT);
    for line in lines {
        plain.extend_from_slice(&line.sequence.to_le_bytes());
        plain.push(u8::from(line.stream == "stderr"));
        let length = u32::try_from(line.content.len())
            .map_err(|_| std::io::Error::other("log line too long to pack"))?;
        plain.extend_from_slice(&length.to_le_bytes());
        plain.extend_from_slice(line.content.as_bytes());
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&plain)?;
    encoder.finish()
}

fn decode_pack(data: &[u8]) -> sqlx::Result<Vec<LogLine>> {
    let mut plain = Vec::new();
    GzDecoder::new(data)
        .read_to_end(&mut plain)
        .map_err(|_| corrupt("not gzip"))?;
    let Some((&format, mut rest)) = plain.split_first() else {
        return Err(corrupt("empty"));
    };
    if format != PACK_FORMAT {
        return Err(corrupt("written by a newer version"));
    }
    let mut lines = Vec::new();
    while !rest.is_empty() {
        let Some((head, tail)) = rest.split_at_checked(13) else {
            return Err(corrupt("cut short"));
        };
        let sequence = i64::from_le_bytes(head[..8].try_into().expect("8 bytes"));
        let stream = if head[8] == 0 { "stdout" } else { "stderr" };
        let length = u32::from_le_bytes(head[9..].try_into().expect("4 bytes")) as usize;
        let Some((content, tail)) = tail.split_at_checked(length) else {
            return Err(corrupt("cut short"));
        };
        lines.push(LogLine {
            sequence,
            content: std::str::from_utf8(content)
                .map_err(|_| corrupt("not UTF-8"))?
                .to_string(),
            stream: stream.to_string(),
        });
        rest = tail;
    }
    Ok(lines)
}

struct StoredPack {
    first_sequence: i64,
    line_count: i64,
    data: Vec<u8>,
}

/// What one statement found of a build after `after`: rows, packs and the
/// number of rows.
struct Stored {
    rows: Vec<LogLine>,
    row_count: i64,
    /// Oldest first.
    packs: Vec<StoredPack>,
}

/// `row_limit` rows, the oldest or the `newest`; all of them without one.
async fn load_stored(
    pool: &SqlitePool,
    build_id: &str,
    after: Option<i64>,
    row_limit: Option<i64>,
    newest: bool,
) -> sqlx::Result<Stored> {
    let order = if newest { "DESC" } else { "ASC" };
    // Without `after` no sequence is left out, not even the lowest possible.
    let (rows_after, packs_after) = match after {
        Some(_) => ("AND sequence > ?2", "AND last_sequence > ?2"),
        None => ("AND ?2 IS NULL", "AND ?2 IS NULL"),
    };
    // One statement, so one snapshot of both tables.
    let sql = format!(
        "SELECT 0 AS kind, sequence, content, stream, NULL AS line_count, NULL AS data FROM \
           (SELECT sequence, content, stream FROM build_logs \
            WHERE build_id = ?1 {rows_after} ORDER BY sequence {order} LIMIT ?3) \
         UNION ALL \
         SELECT 1, first_sequence, NULL, NULL, line_count, data FROM build_log_packs \
            WHERE build_id = ?1 {packs_after} \
         UNION ALL \
         SELECT 2, COUNT(*), NULL, NULL, NULL, NULL FROM build_logs \
            WHERE build_id = ?1 {rows_after}"
    );
    let fetched = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(build_id)
        .bind(after)
        .bind(row_limit.unwrap_or(-1))
        .fetch_all(pool)
        .await?;
    let mut stored = Stored {
        rows: Vec::new(),
        row_count: 0,
        packs: Vec::new(),
    };
    for row in fetched {
        match row.get::<i64, _>("kind") {
            0 => stored.rows.push(LogLine {
                sequence: row.get("sequence"),
                content: row.get("content"),
                stream: row.get("stream"),
            }),
            1 => stored.packs.push(StoredPack {
                first_sequence: row.get("sequence"),
                line_count: row.get("line_count"),
                data: row.get("data"),
            }),
            _ => stored.row_count = row.get("sequence"),
        }
    }
    stored.packs.sort_by_key(|pack| pack.first_sequence);
    Ok(stored)
}

/// Every stored line of a build, oldest first.
pub(crate) async fn load_lines(pool: &SqlitePool, build_id: &str) -> sqlx::Result<Vec<LogLine>> {
    let stored = load_stored(pool, build_id, None, None, false).await?;
    let mut lines = Vec::with_capacity(
        stored.rows.len()
            + stored
                .packs
                .iter()
                .map(|pack| pack.line_count as usize)
                .sum::<usize>(),
    );
    for pack in &stored.packs {
        lines.extend(decode_pack(&pack.data)?);
    }
    lines.extend(stored.rows);
    lines.sort_by_key(|line| line.sequence);
    Ok(lines)
}

/// The first `limit` lines after `after`. Unzips only the packs they are in.
pub(crate) async fn load_page(
    pool: &SqlitePool,
    build_id: &str,
    after: i64,
    limit: i64,
) -> sqlx::Result<Vec<LogLine>> {
    let stored = load_stored(pool, build_id, Some(after), Some(limit), false).await?;
    let limit = limit.max(0) as usize;
    let mut lines = Vec::new();
    for pack in &stored.packs {
        if lines.len() >= limit {
            break;
        }
        lines.extend(
            decode_pack(&pack.data)?
                .into_iter()
                .filter(|line| line.sequence > after),
        );
    }
    lines.extend(stored.rows);
    lines.sort_by_key(|line| line.sequence);
    lines.truncate(limit);
    Ok(lines)
}

/// The last `tail` lines after `after`, oldest first, and how many lines
/// there are after `after`. Unzips only the packs the answer needs.
pub(crate) async fn load_tail(
    pool: &SqlitePool,
    build_id: &str,
    after: i64,
    tail: i64,
) -> sqlx::Result<(Vec<LogLine>, i64)> {
    let stored = load_stored(pool, build_id, Some(after), Some(tail), true).await?;
    let tail = tail.max(0) as usize;
    let mut total = stored.row_count;
    let mut packed: Vec<Vec<LogLine>> = Vec::new();
    let mut have = 0;
    for pack in stored.packs.iter().rev() {
        // Only a pack that starts at or before `after` holds lines that do
        // not count.
        let partial = pack.first_sequence <= after;
        if have < tail || partial {
            let mut lines = decode_pack(&pack.data)?;
            lines.retain(|line| line.sequence > after);
            total += lines.len() as i64;
            have += lines.len();
            packed.push(lines);
        } else {
            total += pack.line_count;
        }
    }
    let mut lines: Vec<LogLine> = packed.into_iter().rev().flatten().collect();
    lines.extend(stored.rows);
    lines.sort_by_key(|line| line.sequence);
    let skip = lines.len().saturating_sub(tail);
    lines.drain(..skip);
    Ok((lines, total))
}

/// How many lines a build has stored.
pub(crate) async fn count_lines(pool: &SqlitePool, build_id: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM build_logs WHERE build_id = ?1) \
              + (SELECT COALESCE(SUM(line_count), 0) FROM build_log_packs WHERE build_id = ?1)",
    )
    .bind(build_id)
    .fetch_one(pool)
    .await
}

/// Moves a packed build's lines back into `build_logs`, inside the caller's
/// write transaction. Does nothing for a build without packs.
pub(crate) async fn unpack_build(conn: &mut SqliteConnection, build_id: &str) -> sqlx::Result<()> {
    let packs: Vec<(i64, Vec<u8>)> = sqlx::query_as(
        "SELECT created_at, data FROM build_log_packs WHERE build_id = ?1 ORDER BY first_sequence",
    )
    .bind(build_id)
    .fetch_all(&mut *conn)
    .await?;
    if packs.is_empty() {
        return Ok(());
    }
    for (created_at, data) in packs {
        let lines = decode_pack(&data)?;
        for batch in lines.chunks(100) {
            let mut insert = QueryBuilder::<Sqlite>::new(
                "INSERT OR IGNORE INTO build_logs (id, build_id, sequence, content, stream, created_at) ",
            );
            insert.push_values(batch, |mut row, line| {
                row.push_bind(Uuid::now_v7().to_string())
                    .push_bind(build_id)
                    .push_bind(line.sequence)
                    .push_bind(&line.content)
                    .push_bind(&line.stream)
                    .push_bind(created_at);
            });
            insert.build().execute(&mut *conn).await?;
        }
    }
    sqlx::query("DELETE FROM build_log_packs WHERE build_id = ?1")
        .bind(build_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The rows of a build as the packer saw them; unchanged rows give the same.
async fn row_extent(
    conn: &mut SqliteConnection,
    build_id: &str,
) -> sqlx::Result<(i64, Option<i64>, Option<i64>, Option<i64>)> {
    sqlx::query_as(
        "SELECT COUNT(*), MIN(sequence), MAX(sequence), MAX(created_at) \
         FROM build_logs WHERE build_id = ?1",
    )
    .bind(build_id)
    .fetch_one(conn)
    .await
}

/// Packs one build's rows if it is finished and quiet since `quiet_since`.
/// Returns the number of lines packed. One transaction: after a crash the
/// lines are all rows or all packs.
pub(crate) async fn pack_build(
    pool: &SqlitePool,
    build_id: &str,
    quiet_since: i64,
) -> anyhow::Result<usize> {
    match zip_rows(pool, build_id, quiet_since).await? {
        Some(zipped) => store_packs(pool, build_id, zipped).await,
        None => Ok(0),
    }
}

/// A build's rows as packs, and what the rows looked like when they were read.
struct Zipped {
    seen: (i64, Option<i64>, Option<i64>, Option<i64>),
    newest: Option<i64>,
    packs: Vec<(i64, i64, i64, Vec<u8>)>,
}

/// Reads and zips a quiet build's rows without the write lock.
async fn zip_rows(
    pool: &SqlitePool,
    build_id: &str,
    quiet_since: i64,
) -> anyhow::Result<Option<Zipped>> {
    let rows: Vec<(i64, String, String, i64)> = sqlx::query_as(
        "SELECT sequence, content, stream, created_at FROM build_logs \
         WHERE build_id = ?1 ORDER BY sequence",
    )
    .bind(build_id)
    .fetch_all(pool)
    .await?;
    let newest = rows.iter().map(|row| row.3).max();
    if newest.is_none_or(|newest| newest > quiet_since) {
        return Ok(None);
    }
    let seen = (
        rows.len() as i64,
        rows.first().map(|row| row.0),
        rows.last().map(|row| row.0),
        newest,
    );
    let packs = tokio::task::spawn_blocking(move || {
        let lines: Vec<LogLine> = rows
            .into_iter()
            .map(|(sequence, content, stream, _)| LogLine {
                sequence,
                content,
                stream,
            })
            .collect();
        lines
            .chunks(PACK_LINES)
            .map(|chunk| {
                let first = chunk.first().expect("chunks are not empty").sequence;
                let last = chunk.last().expect("chunks are not empty").sequence;
                encode_pack(chunk).map(|data| (first, last, chunk.len() as i64, data))
            })
            .collect::<std::io::Result<Vec<_>>>()
    })
    .await??;
    Ok(Some(Zipped {
        seen,
        newest,
        packs,
    }))
}

/// Swaps the rows for their packs, unless the build or its rows changed
/// since they were read: a line that arrived meanwhile is in no pack, and
/// deleting the rows would lose it.
async fn store_packs(pool: &SqlitePool, build_id: &str, zipped: Zipped) -> anyhow::Result<usize> {
    let Zipped {
        seen,
        newest,
        packs,
    } = zipped;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM builds WHERE id = ?1")
        .bind(build_id)
        .fetch_optional(&mut *tx)
        .await?;
    if !status.is_some_and(|status| is_terminal_build_status(&status))
        || row_extent(&mut tx, build_id).await? != seen
    {
        // Deleted, or lines arrived meanwhile: a later round looks again.
        tx.rollback().await?;
        return Ok(0);
    }
    // Rows beside packs should not exist. Make them all rows; the next round
    // packs them together.
    let has_packs: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM build_log_packs WHERE build_id = ?1)")
            .bind(build_id)
            .fetch_one(&mut *tx)
            .await?;
    if has_packs {
        unpack_build(&mut tx, build_id).await?;
        tx.commit().await?;
        return Ok(0);
    }
    for (first, last, line_count, data) in packs {
        sqlx::query(
            "INSERT INTO build_log_packs \
             (build_id, first_sequence, last_sequence, line_count, created_at, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(build_id)
        .bind(first)
        .bind(last)
        .bind(line_count)
        .bind(newest)
        .bind(data)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM build_logs WHERE build_id = ?1")
        .bind(build_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(seen.0 as usize)
}

/// One round of packing. Looks at the builds that have rows, in id order
/// from `cursor`, and packs the finished, quiet ones. Returns the builds and
/// lines packed.
pub(crate) async fn pack_round(
    pool: &SqlitePool,
    cursor: &mut String,
    now: i64,
) -> anyhow::Result<(usize, usize)> {
    // Steps through the distinct build ids of the index, one seek each, so
    // the cost follows the number of builds with rows, not the rows.
    let candidates: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "WITH RECURSIVE ids(id) AS ( \
            SELECT MIN(build_id) FROM build_logs WHERE build_id > ?1 \
            UNION ALL \
            SELECT (SELECT MIN(build_id) FROM build_logs WHERE build_id > ids.id) \
            FROM ids WHERE ids.id IS NOT NULL LIMIT ?2) \
         SELECT ids.id, b.status, COALESCE(b.finished_at, b.updated_at) \
         FROM ids JOIN builds b ON b.id = ids.id ORDER BY ids.id",
    )
    .bind(cursor.as_str())
    .bind(PACK_SCAN_PER_ROUND)
    .fetch_all(pool)
    .await?;
    let quiet_since = now - PACK_GRACE_SECS;
    let mut builds = 0;
    let mut lines = 0;
    let mut reached_end = (candidates.len() as i64) < PACK_SCAN_PER_ROUND;
    for (build_id, status, finished_at) in candidates {
        if builds >= PACK_BUILDS_PER_ROUND || lines >= PACK_LINES_PER_ROUND {
            reached_end = false;
            break;
        }
        cursor.clone_from(&build_id);
        if !is_terminal_build_status(&status)
            || finished_at.is_none_or(|finished_at| finished_at > quiet_since)
        {
            continue;
        }
        match pack_build(pool, &build_id, quiet_since).await {
            Ok(0) => {}
            Ok(packed) => {
                builds += 1;
                lines += packed;
            }
            Err(error) => {
                warn!(error = %error, build_id = %build_id, "log packing: build failed");
            }
        }
        tokio::task::yield_now().await;
    }
    if reached_end {
        cursor.clear();
    }
    Ok((builds, lines))
}

/// Packs the logs of finished builds for as long as the daemon runs.
pub(crate) async fn log_pack_monitor(pool: SqlitePool) {
    if std::env::var(PACKING_SWITCH).is_ok_and(|value| value.trim().eq_ignore_ascii_case("off")) {
        info!("log packing is off ({PACKING_SWITCH}=off)");
        return;
    }
    tokio::time::sleep(Duration::from_secs(20)).await;
    let mut cursor = String::new();
    let mut backlog = (0usize, 0usize);
    loop {
        let pause = match pack_round(&pool, &mut cursor, now_unix()).await {
            Ok((0, _)) if cursor.is_empty() => {
                if backlog.0 > 0 {
                    info!(
                        builds = backlog.0,
                        lines = backlog.1,
                        "log packing: caught up"
                    );
                    backlog = (0, 0);
                }
                PACK_IDLE_PAUSE
            }
            Ok((builds, lines)) => {
                backlog.0 += builds;
                backlog.1 += lines;
                PACK_BUSY_PAUSE
            }
            Err(error) => {
                warn!(error = %error, "log packing: round failed");
                PACK_IDLE_PAUSE
            }
        };
        tokio::time::sleep(pause).await;
    }
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    use super::*;
    use crate::logs::{load_pending_log_page, load_step_log_rows, store_log_chunks};
    use crate::store::test_db::TestDaemon;

    const LATER: i64 = 1_000_000;

    fn marker(name: &str) -> String {
        format!(
            "[oore-step] {}",
            serde_json::json!({ "event": "start", "name": name })
        )
    }

    fn random_log(rng: &mut StdRng, from: i64, count: i64) -> Vec<BuildLogChunk> {
        (from..from + count)
            .map(|sequence| {
                let content = match rng.gen_range(0..40) {
                    0 => marker(["checkout", "build-1", "test"][rng.gen_range(0..3)]),
                    1 => "error: Gradle task assembleRelease failed with exit code 1".to_string(),
                    2 => "é".repeat(rng.gen_range(0..3000)),
                    3 => String::new(),
                    4 => format!("two\nlines {sequence}\n"),
                    5 => "FAILURE: Build failed with an exception.".to_string(),
                    _ => format!("line {sequence} {}", "word ".repeat(rng.gen_range(0..12))),
                };
                BuildLogChunk {
                    sequence,
                    content,
                    stream: if rng.gen_bool(0.2) {
                        "stderr"
                    } else {
                        "stdout"
                    }
                    .to_string(),
                }
            })
            .collect()
    }

    async fn start(builds: &[&str]) -> TestDaemon {
        let daemon = TestDaemon::start_with_setup(
            &[
                "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
                 VALUES ('owner', 'owner@example.com', 'owner', 'owner', 0, 0)",
                "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
                 VALUES ('p1', 'Kite', 'owner', 0, 0)",
                "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
                 VALUES ('pl1', 'p1', 'Release', 0, 0)",
            ],
            Some(None),
        )
        .await;
        for (number, build) in builds.iter().enumerate() {
            sqlx::query(
                "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, \
                   trigger_type, queued_at, created_at, updated_at) \
                 VALUES (?1, 'p1', 'pl1', ?2, 'running', 'manual', 0, 0, 0)",
            )
            .bind(build)
            .bind(number as i64 + 1)
            .execute(&daemon.pool)
            .await
            .unwrap();
        }
        daemon
    }

    async fn finish(pool: &SqlitePool, build: &str) {
        let steps = serde_json::json!([
            {"name": "checkout", "status": "success", "exit_code": 0,
             "started_at": 1, "finished_at": 2, "duration_ms": 1000},
            {"name": "build-1", "status": "failed", "exit_code": 1,
             "started_at": 2, "finished_at": 3, "duration_ms": 1000},
        ]);
        sqlx::query(
            "UPDATE builds SET status = 'failed', finished_at = 3, step_results = ?2 WHERE id = ?1",
        )
        .bind(build)
        .bind(steps.to_string())
        .execute(pool)
        .await
        .unwrap();
    }

    async fn append(pool: &SqlitePool, build: &str, chunks: &[BuildLogChunk], rng: &mut StdRng) {
        let mut rest = chunks;
        while !rest.is_empty() {
            let (now, later) = rest.split_at(rng.gen_range(1..=700).min(rest.len()));
            store_log_chunks(pool, build, now, 0).await.unwrap();
            rest = later;
        }
    }

    async fn counts(pool: &SqlitePool, build: &str) -> (i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM build_logs WHERE build_id = ?1), \
                    (SELECT COUNT(*) FROM build_log_packs WHERE build_id = ?1)",
        )
        .bind(build)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// The answer of every reader of a build's log, as text.
    async fn read_everything(daemon: &TestDaemon, token: &str, build: &str) -> Vec<String> {
        let mut answers = Vec::new();
        let all = load_step_log_rows(&daemon.pool, build).await.unwrap();
        let sequences: Vec<i64> = all.iter().map(|row| row.sequence).collect();
        answers.push(
            all.iter()
                .map(|row| {
                    format!(
                        "{} {} {:?} {:?}\n",
                        row.sequence, row.stream, row.step, row.content
                    )
                })
                .collect(),
        );
        // The live stream's pages.
        let mut streamed = String::new();
        let mut after = -1;
        loop {
            let page = load_pending_log_page(&daemon.pool, build, after)
                .await
                .unwrap();
            let Some(last) = page.last() else { break };
            after = last.sequence;
            streamed.push_str(&serde_json::to_string(&page).unwrap());
        }
        answers.push(streamed);

        let middle = sequences.get(sequences.len() / 2).copied().unwrap_or(0);
        let late = sequences
            .get(sequences.len().saturating_sub(40))
            .copied()
            .unwrap_or(0);
        let mut paths = vec![
            "logs".to_string(),
            "logs?limit=5000".to_string(),
            "logs?limit=5000&after_sequence=4999".to_string(),
            "logs?limit=1".to_string(),
            format!("logs?limit=7&after_sequence={middle}"),
            format!("logs?limit=1500&after_sequence={late}"),
            format!("logs?after_sequence={}", after + 5),
            "logs?tail=100".to_string(),
            "logs?tail=5000".to_string(),
            format!("logs?tail=3&after_sequence={middle}"),
            format!("logs?tail=1200&after_sequence={middle}"),
            format!("logs?tail=100&after_sequence={late}"),
            "logs?step=build-1".to_string(),
            "logs?step=build-1&tail=20".to_string(),
            "logs?step=checkout&limit=3".to_string(),
            "logs?search=gradle".to_string(),
            "logs?search=FAILURE&context=2&tail=50".to_string(),
            format!("logs?search=omitted&after_sequence={middle}"),
            "diagnosis".to_string(),
            "diagnosis?tail=200".to_string(),
            "failure-hint".to_string(),
            "logs/stream".to_string(),
        ];
        // Every page of the whole log.
        let mut page_after = -1;
        for sequence in sequences.iter().skip(999).step_by(1000) {
            paths.push(format!("logs?limit=1000&after_sequence={page_after}"));
            page_after = *sequence;
        }
        for path in paths {
            diag("", 0);
            for accept in ["application/json", "text/plain"] {
                if accept == "text/plain" && !path.starts_with("logs?") {
                    continue;
                }
                let began = std::time::Instant::now();
                diag(&format!("asked {build} {path} {accept}"), 0);
                let response = daemon
                    .client
                    .get(format!("{}/v1/builds/{build}/{path}", daemon.base))
                    .timeout(Duration::from_secs(40))
                    .bearer_auth(token)
                    .header("accept", accept)
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let total = response
                    .headers()
                    .get("x-oore-log-total")
                    .map(|value| value.to_str().unwrap().to_string());
                let body = match response.text().await {
                    Ok(body) => body,
                    Err(error) => panic!("DIAG {build} {path} {accept}: {error:?}"),
                };
                diag(
                    path.split(['=', '&']).next().unwrap(),
                    began.elapsed().as_micros(),
                );
                assert!(status.is_success(), "{path}: {status} {body}");
                answers.push(format!("{path} {accept} {total:?}\n{body}"));
            }
        }
        answers
    }

    /// DIAGNOSTIC, to be removed: time spent per kind of request.
    #[allow(clippy::type_complexity)]
    fn diag(kind: &str, micros: u128) {
        use std::collections::BTreeMap;
        use std::sync::{LazyLock, Mutex};
        static SPENT: LazyLock<Mutex<(std::time::Instant, BTreeMap<String, (u32, u128, u128)>)>> =
            LazyLock::new(|| Mutex::new((std::time::Instant::now(), BTreeMap::new())));
        let mut spent = SPENT.lock().unwrap();
        if kind == "print" {
            for (kind, (count, total, max)) in &spent.1 {
                eprintln!(
                    "DIAG {kind}: {count} took {} ms, longest {} ms",
                    total / 1000,
                    max / 1000
                );
            }
            eprintln!("DIAG all {:?}", spent.0.elapsed());
            return;
        }
        if kind.is_empty() {
            if spent.0.elapsed() > Duration::from_secs(230) {
                let text = format!("{:?}", spent.1);
                drop(spent);
                panic!("DIAG too slow: {text}");
            }
            return;
        }
        if let Some(asked) = kind.strip_prefix("asked ") {
            spent.1.retain(|kind, _| !kind.starts_with("last "));
            spent.1.insert(format!("last {asked}"), (0, 0, 0));
            return;
        }
        let entry = spent.1.entry(kind.to_string()).or_default();
        entry.0 += 1;
        entry.1 += micros;
        entry.2 = entry.2.max(micros);
    }

    async fn assert_same(
        reference: &TestDaemon,
        packed: &TestDaemon,
        tokens: (&str, &str),
        build: &str,
        when: &str,
    ) {
        diag(&format!("asked stage {build} {when}"), 0);
        let expected = read_everything(reference, tokens.0, build).await;
        let actual = read_everything(packed, tokens.1, build).await;
        assert_eq!(expected.len(), actual.len());
        for (expected, actual) in expected.iter().zip(&actual) {
            assert!(
                expected == actual,
                "{build} {when}: {} differs",
                expected.lines().next().unwrap_or_default()
            );
        }
        assert_eq!(
            counts(&reference.pool, build).await.1,
            0,
            "reference packed"
        );
    }

    async fn pack_all(pool: &SqlitePool) {
        let mut cursor = String::new();
        loop {
            pack_round(pool, &mut cursor, LATER).await.unwrap();
            if cursor.is_empty() {
                break;
            }
        }
    }

    /// Random logs, read through every reader, give the same bytes whether
    /// the log was never packed, is packed, got a late line after packing, or
    /// was packed again.
    #[tokio::test]
    async fn every_reader_answers_the_same_for_packed_and_unpacked_logs() {
        let mut rng = StdRng::seed_from_u64(0x00e5_10c5);
        // DIAGNOSTIC, to be removed.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(240));
            diag("print", 0);
            let pid = std::process::id().to_string();
            let _ = std::process::Command::new("sample")
                .args([pid.as_str(), "2", "-mayDie", "-file", "/dev/stdout"])
                .status();
            std::process::exit(1);
        });
        let sizes = [
            0,
            1,
            999,
            1_000,
            1_001,
            rng.gen_range(2..900),
            rng.gen_range(1_002..6_000),
            // Past the cap: the head, the "[oore] N log lines omitted" marker
            // and the latest lines.
            10_000 + rng.gen_range(1..900),
        ];
        let names: Vec<String> = (0..sizes.len()).map(|case| format!("case{case}")).collect();
        let builds: Vec<&str> = names.iter().map(String::as_str).collect();
        let reference = start(&builds).await;
        let packed = start(&builds).await;
        // The reference must stay rows, also when its own daemon gets to it.
        sqlx::query(
            "CREATE TRIGGER reference_stays_rows BEFORE INSERT ON build_log_packs \
             BEGIN SELECT RAISE(ABORT, 'reference'); END",
        )
        .execute(&reference.pool)
        .await
        .unwrap();
        let reference_token = reference.session("owner").await;
        let packed_token = packed.session("owner").await;
        let tokens = (reference_token.as_str(), packed_token.as_str());

        for (build, size) in builds.iter().zip(sizes) {
            let log = random_log(&mut rng, 0, size);
            diag(&format!("asked append {build}"), 0);
            for daemon in [&reference, &packed] {
                let mut chunking = StdRng::seed_from_u64(size as u64);
                append(&daemon.pool, build, &log, &mut chunking).await;
            }
            // A running build is never packed.
            diag(&format!("asked pack_all {build}"), 0);
            pack_all(&packed.pool).await;
            diag(&format!("asked packed {build}"), 0);
            assert_eq!(counts(&packed.pool, build).await.1, 0);

            for daemon in [&reference, &packed] {
                finish(&daemon.pool, build).await;
            }
            assert_same(&reference, &packed, tokens, build, "before packing").await;

            diag(&format!("asked pack_all {build}"), 0);
            pack_all(&packed.pool).await;
            diag(&format!("asked packed {build}"), 0);
            let (rows, packs) = counts(&packed.pool, build).await;
            assert_eq!(rows, 0, "{build}");
            assert_eq!(packs, (size.min(10_000) + 999) / 1_000, "{build}");
            assert_same(&reference, &packed, tokens, build, "packed").await;

            // A late request: the last lines again, then new ones.
            let late = random_log(&mut rng, (size - 20).max(0), 60);
            for daemon in [&reference, &packed] {
                let appended = store_log_chunks(&daemon.pool, build, &late, 0)
                    .await
                    .unwrap();
                assert_eq!(appended, 60 - size.min(20), "{build}");
            }
            assert_same(&reference, &packed, tokens, build, "late line").await;

            diag(&format!("asked pack_all {build}"), 0);
            pack_all(&packed.pool).await;
            diag(&format!("asked packed {build}"), 0);
            assert_eq!(counts(&packed.pool, build).await.0, 0, "{build}");
            assert_same(&reference, &packed, tokens, build, "packed again").await;
            eprintln!("DIAG {build} {size}");
            diag("print", 0);
        }

        let marker: (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), SUM(content LIKE '[oore] % log lines omitted.%') FROM build_logs \
             WHERE build_id = ?1",
        )
        .bind(builds[sizes.len() - 1])
        .fetch_one(&reference.pool)
        .await
        .unwrap();
        assert_eq!(marker, (10_000, 1));
    }

    async fn pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'dev@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) VALUES ('p1', 'App', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) VALUES ('pl1', 'p1', 'main', 0, 0)",
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, queued_at, finished_at, created_at, updated_at) \
             VALUES ('b1', 'p1', 'pl1', 1, 'succeeded', 'manual', 0, 100, 0, 0), \
                    ('b2', 'p1', 'pl1', 2, 'running', 'manual', 0, NULL, 0, 0)",
        ])
        .await
    }

    async fn packs(pool: &SqlitePool) -> Vec<(String, i64, i64, i64, Vec<u8>)> {
        sqlx::query_as(
            "SELECT build_id, first_sequence, last_sequence, line_count, data \
             FROM build_log_packs ORDER BY build_id, first_sequence",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[test]
    fn a_pack_gives_back_the_lines_it_was_made_of() {
        let mut rng = StdRng::seed_from_u64(7);
        let lines: Vec<LogLine> = random_log(&mut rng, -3, 500)
            .into_iter()
            .map(|chunk| LogLine {
                sequence: chunk.sequence,
                content: chunk.content,
                stream: chunk.stream,
            })
            .collect();
        let data = encode_pack(&lines).unwrap();
        assert_eq!(decode_pack(&data).unwrap(), lines);
        assert!(decode_pack(&data[..data.len() / 2]).is_err());
        assert!(decode_pack(&encode_pack(&[]).unwrap()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn packing_waits_for_the_end_of_the_build_and_runs_once() {
        let pool = pool().await;
        let mut rng = StdRng::seed_from_u64(1);
        let log = random_log(&mut rng, 0, 2_300);
        store_log_chunks(&pool, "b1", &log, 150).await.unwrap();
        store_log_chunks(&pool, "b2", &log, 150).await.unwrap();
        let before = load_lines(&pool, "b1").await.unwrap();
        let bytes: usize = before.iter().map(|line| line.content.len()).sum();

        // Finished, but its last line is younger than the grace period.
        let mut cursor = String::new();
        let packed = pack_round(&pool, &mut cursor, 150 + PACK_GRACE_SECS - 1)
            .await
            .unwrap();
        assert_eq!(packed, (0, 0));
        assert!(packs(&pool).await.is_empty());

        let packed = pack_round(&pool, &mut cursor, 150 + PACK_GRACE_SECS)
            .await
            .unwrap();
        assert_eq!(packed, (1, 2_300));
        let first = packs(&pool).await;
        // The running build keeps its rows; the finished one has none left.
        assert_eq!(counts(&pool, "b2").await, (2_300, 0));
        assert_eq!(counts(&pool, "b1").await, (0, 3));
        assert_eq!(
            first
                .iter()
                .map(|pack| (pack.1, pack.2, pack.3))
                .collect::<Vec<_>>(),
            [(0, 999, 1_000), (1_000, 1_999, 1_000), (2_000, 2_299, 300)]
        );
        let stored: usize = first.iter().map(|pack| pack.4.len()).sum();
        assert!(stored * 5 < bytes, "{stored} bytes packed from {bytes}");

        // Again: nothing to do, nothing changes.
        for _ in 0..3 {
            let packed = pack_round(&pool, &mut cursor, LATER).await.unwrap();
            assert_eq!(packed, (0, 0));
        }
        assert_eq!(pack_build(&pool, "b1", LATER).await.unwrap(), 0);
        assert_eq!(pack_build(&pool, "b2", LATER).await.unwrap(), 0);
        assert_eq!(packs(&pool).await, first);
        assert_eq!(load_lines(&pool, "b1").await.unwrap(), before);
        assert_eq!(count_lines(&pool, "b1").await.unwrap(), 2_300);
    }

    /// Packing that fails half way leaves the rows as they were and no pack.
    fn lines(sequences: std::ops::Range<i64>) -> Vec<BuildLogChunk> {
        sequences
            .map(|sequence| BuildLogChunk {
                sequence,
                content: format!("line {sequence}"),
                stream: "stdout".to_string(),
            })
            .collect()
    }

    #[tokio::test]
    async fn a_line_that_arrives_while_rows_are_zipped_is_not_lost() {
        let pool = pool().await;
        store_log_chunks(&pool, "b1", &lines(0..1_500), 0)
            .await
            .unwrap();
        let zipped = zip_rows(&pool, "b1", LATER).await.unwrap().unwrap();
        store_log_chunks(&pool, "b1", &lines(1_500..1_501), 0)
            .await
            .unwrap();
        assert_eq!(store_packs(&pool, "b1", zipped).await.unwrap(), 0);
        assert_eq!(counts(&pool, "b1").await, (1_501, 0));
        assert_eq!(pack_build(&pool, "b1", LATER).await.unwrap(), 1_501);
        assert_eq!(load_lines(&pool, "b1").await.unwrap().len(), 1_501);
    }

    /// The lowest sequence there is belongs to the log like any other.
    #[tokio::test]
    async fn every_line_is_read_whatever_its_sequence() {
        let pool = pool().await;
        let mut odd = lines(0..3);
        odd[0].sequence = i64::MIN;
        odd[2].sequence = i64::MAX;
        store_log_chunks(&pool, "b1", &odd, 0).await.unwrap();
        let sequences = |lines: Vec<LogLine>| -> Vec<i64> {
            lines.into_iter().map(|line| line.sequence).collect()
        };
        let all = vec![i64::MIN, 1, i64::MAX];
        assert_eq!(sequences(load_lines(&pool, "b1").await.unwrap()), all);
        assert_eq!(pack_build(&pool, "b1", LATER).await.unwrap(), 3);
        assert_eq!(sequences(load_lines(&pool, "b1").await.unwrap()), all);
    }

    #[tokio::test]
    async fn a_failed_packing_leaves_the_rows() {
        let pool = pool().await;
        let mut rng = StdRng::seed_from_u64(2);
        store_log_chunks(&pool, "b1", &random_log(&mut rng, 0, 1_500), 0)
            .await
            .unwrap();
        let before = load_lines(&pool, "b1").await.unwrap();
        // Fails after the packs are inserted, before the rows are gone.
        sqlx::query(
            "CREATE TRIGGER fail_packing BEFORE DELETE ON build_logs \
             BEGIN SELECT RAISE(ABORT, 'stopped'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert!(pack_build(&pool, "b1", LATER).await.is_err());
        assert_eq!(counts(&pool, "b1").await, (1_500, 0));
        assert_eq!(load_lines(&pool, "b1").await.unwrap(), before);

        sqlx::query("DROP TRIGGER fail_packing")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(pack_build(&pool, "b1", LATER).await.unwrap(), 1_500);
        assert_eq!(counts(&pool, "b1").await, (0, 2));
        assert_eq!(load_lines(&pool, "b1").await.unwrap(), before);
    }

    #[tokio::test]
    async fn deleting_a_build_removes_its_packs() {
        let pool = pool().await;
        let mut rng = StdRng::seed_from_u64(3);
        store_log_chunks(&pool, "b1", &random_log(&mut rng, 0, 1_200), 0)
            .await
            .unwrap();
        assert_eq!(pack_build(&pool, "b1", LATER).await.unwrap(), 1_200);
        assert_eq!(packs(&pool).await.len(), 2);

        sqlx::query("DELETE FROM builds WHERE id = 'b1'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(packs(&pool).await.is_empty());
        assert!(load_lines(&pool, "b1").await.unwrap().is_empty());
    }

    /// A late line makes the packed log rows again, in order, and the log is
    /// packed again only after it has been quiet for the grace period.
    #[tokio::test]
    async fn a_late_line_is_stored_in_order_and_packed_later() {
        let pool = pool().await;
        let mut rng = StdRng::seed_from_u64(4);
        store_log_chunks(&pool, "b1", &random_log(&mut rng, 0, 1_050), 0)
            .await
            .unwrap();
        assert_eq!(pack_build(&pool, "b1", LATER).await.unwrap(), 1_050);

        let late = random_log(&mut rng, 1_040, 20);
        let appended = store_log_chunks(&pool, "b1", &late, LATER).await.unwrap();
        assert_eq!(appended, 10);
        assert_eq!(counts(&pool, "b1").await, (1_060, 0));
        let lines = load_lines(&pool, "b1").await.unwrap();
        assert_eq!(
            lines.iter().map(|line| line.sequence).collect::<Vec<_>>(),
            (0..1_060).collect::<Vec<_>>()
        );
        assert_eq!(lines[1_059].content, late[19].content);

        let mut cursor = String::new();
        let packed = pack_round(&pool, &mut cursor, LATER + PACK_GRACE_SECS - 1)
            .await
            .unwrap();
        assert_eq!(packed, (0, 0));
        let packed = pack_round(&pool, &mut cursor, LATER + PACK_GRACE_SECS)
            .await
            .unwrap();
        assert_eq!(packed, (1, 1_060));
        assert_eq!(load_lines(&pool, "b1").await.unwrap(), lines);
    }
}
