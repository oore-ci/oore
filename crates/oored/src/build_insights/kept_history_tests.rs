//! The history kept in memory must never answer differently from one read
//! afresh.

use super::*;
use crate::session::{TokenGrant, scope_request};

const START: i64 = 1_760_000_000;
const APPS: u64 = 4;

/// Splitmix64, so a failure repeats.
struct Dice(u64);

impl Dice {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % limit
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

async fn run(pool: &SqlitePool, sql: String) {
    sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .execute(pool)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

async fn pool() -> SqlitePool {
    let pool = crate::store::test_db::pool_with_sql(&[
        "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
         VALUES ('lead', 'lead@example.com', 's1', 'owner', 0, 0), \
                ('dev', 'dev@example.com', 's2', 'developer', 0, 0)",
    ])
    .await;
    for app in 0..APPS {
        run(
            &pool,
            format!(
                "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
                 VALUES ('p{app}', 'App {app}', 'lead', 0, 0)"
            ),
        )
        .await;
        for kind in ["pr", "release"] {
            add_pipeline(&pool, app, kind).await;
        }
    }
    pool
}

async fn add_pipeline(pool: &SqlitePool, app: u64, kind: &str) {
    run(
        pool,
        format!(
            "INSERT OR IGNORE INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('p{app}-{kind}', 'p{app}', '{kind}', 0, 0)"
        ),
    )
    .await;
}

async fn join_app(pool: &SqlitePool, app: u64) {
    run(
        pool,
        format!(
            "INSERT OR IGNORE INTO project_members \
             (id, project_id, user_id, role, created_by, created_at, updated_at) \
             VALUES ('m{app}', 'p{app}', 'dev', 'developer', 'lead', 0, 0)"
        ),
    )
    .await;
}

async fn add_build(
    pool: &SqlitePool,
    number: u64,
    app: u64,
    kind: &str,
    status: &str,
    times: (i64, Option<i64>, Option<i64>),
) {
    let time = |at: Option<i64>| at.map_or("NULL".to_string(), |at| at.to_string());
    let (queued, started, finished) = (times.0, time(times.1), time(times.2));
    run(
        pool,
        format!(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
             queued_at, started_at, finished_at, created_at, updated_at) \
             VALUES ('b{number}', 'p{app}', 'p{app}-{kind}', {number}, '{status}', 'manual', \
             {queued}, {started}, {finished}, {queued}, {queued})"
        ),
    )
    .await;
}

fn limited_token() -> Arc<TokenGrant> {
    Arc::new(TokenGrant {
        id: "t".into(),
        name: "t".into(),
        abilities: Vec::new(),
        project_ids: vec!["p1".into(), "p3".into()],
        approval_abilities: Vec::new(),
        abilities_chosen: true,
        mcp_only: false,
    })
}

const OWNER: Scope<'static> = Scope {
    member_user_id: None,
    project_id: None,
};
const DEVELOPER: Scope<'static> = Scope {
    member_user_id: Some("dev"),
    project_id: None,
};

async fn assert_same_as_afresh(
    pool: &SqlitePool,
    kept: &BuildHistory,
    ask: (i64, i64),
    now: i64,
    step: &str,
) {
    let one_app = Scope {
        project_id: Some("p1"),
        ..DEVELOPER
    };
    for (who, scope, token) in [
        ("owner", &OWNER, None),
        ("developer", &DEVELOPER, None),
        ("developer, one app", &one_app, None),
        ("owner's limited token", &OWNER, Some(limited_token())),
        (
            "developer's limited token",
            &DEVELOPER,
            Some(limited_token()),
        ),
    ] {
        scope_request(token, Arc::default(), async {
            let (days, offset) = ask;
            let afresh = BuildHistory::default();
            assert_eq!(
                load_build_insights(pool, kept, scope, days, offset, 3, now)
                    .await
                    .unwrap(),
                load_build_insights(pool, &afresh, scope, days, offset, 3, now)
                    .await
                    .unwrap(),
                "{who}, {days} days, after {step}"
            );
        })
        .await;
    }
}

#[tokio::test]
async fn kept_history_answers_like_a_fresh_read_after_any_write() {
    const DONE: &str = "('succeeded', 'failed', 'canceled', 'timed_out')";
    let pool = pool().await;
    let kept = BuildHistory::default();
    let mut dice = Dice(7);
    let mut now = START;
    join_app(&pool, 1).await;

    for number in 0..500_u64 {
        let app = dice.below(APPS);
        let kind = dice.pick(&["pr", "release"]);
        let end = dice.pick(&["succeeded", "failed", "failed", "canceled", "timed_out"]);
        // A build picked at random among those that `condition` fits.
        let some = |condition: &str, dice: &mut Dice| {
            format!(
                "id = (SELECT id FROM builds WHERE {condition} \
                 ORDER BY id LIMIT 1 OFFSET {})",
                dice.below(5)
            )
        };
        let sql = match dice.below(18) {
            0..=3 => {
                add_pipeline(&pool, app, kind).await;
                add_build(&pool, number, app, kind, "queued", (now, None, None)).await;
                String::new()
            }
            4 => {
                // An old one, some of them too old to count.
                let ended = now - dice.below(200 * DAY as u64) as i64;
                add_pipeline(&pool, app, kind).await;
                let times = (ended - 900, Some(ended - 600), Some(ended));
                add_build(&pool, number, app, kind, end, times).await;
                String::new()
            }
            5..=7 => format!(
                "UPDATE builds SET status = 'running', started_at = {now} WHERE {}",
                some("status = 'queued'", &mut dice)
            ),
            8..=10 => format!(
                "UPDATE builds SET status = '{end}', finished_at = {now} WHERE {}",
                some("status IN ('queued', 'running')", &mut dice)
            ),
            11 => format!(
                "UPDATE builds SET status = 'queued', started_at = NULL WHERE {}",
                some("status = 'running'", &mut dice)
            ),
            12 => format!(
                "UPDATE builds SET approval_state = 'approved', approval_decided_at = queued_at + 5 \
                 WHERE {}",
                some("approval_decided_at IS NULL", &mut dice)
            ),
            13 => format!(
                "UPDATE builds SET expired_from = status, status = 'expired' WHERE {}",
                some(&format!("status IN {DONE}"), &mut dice)
            ),
            14 => match dice.below(3) {
                0 => {
                    let pipeline = format!("p{app}-{kind}");
                    run(
                        &pool,
                        format!("DELETE FROM builds WHERE pipeline_id = '{pipeline}'"),
                    )
                    .await;
                    format!("DELETE FROM pipelines WHERE id = '{pipeline}'")
                }
                _ => format!("DELETE FROM builds WHERE {}", some("1 = 1", &mut dice)),
            },
            15 => format!(
                "UPDATE {} SET name = 'Renamed {number}' WHERE id LIKE 'p{app}%'",
                dice.pick(&["projects", "pipelines"])
            ),
            16 => {
                join_app(&pool, app).await;
                String::new()
            }
            _ => format!("DELETE FROM project_members WHERE project_id = 'p{app}'"),
        };
        if !sql.is_empty() {
            run(&pool, sql.clone()).await;
        }
        // Mostly minutes, at times over midnight or a long quiet spell.
        now += match dice.below(40) {
            0 => 20 * DAY,
            1..=4 => DAY,
            _ => dice.below(900) as i64,
        };
        // Not after every write, so that several changes are caught up at once.
        if dice.below(3) > 0 {
            let days = WINDOWS[dice.below(4) as usize];
            let offset = [0, 330, -720, 840][dice.below(4) as usize];
            assert_same_as_afresh(&pool, &kept, (days, offset), now, &sql).await;
        }
    }
}

#[tokio::test]
async fn someone_removed_from_an_app_loses_it_at_once() {
    let pool = pool().await;
    let kept = BuildHistory::default();
    join_app(&pool, 1).await;
    for app in [1, 2] {
        let times = (START - 90, Some(START - 60), Some(START - 30));
        add_build(&pool, app, app, "pr", "failed", times).await;
    }
    let ask = |scope: &'static Scope<'static>| {
        let (pool, kept) = (&pool, &kept);
        async move {
            let answer = load_build_insights(pool, kept, scope, 90, 0, 200, START)
                .await
                .unwrap();
            let apps: Vec<String> = answer.projects.into_iter().map(|p| p.project_id).collect();
            (apps, answer.failing_pipelines.len(), answer.totals.failed)
        }
    };
    assert_eq!(ask(&OWNER).await.2, 2);
    assert_eq!(ask(&DEVELOPER).await, (vec!["p1".to_string()], 1, 1));

    run(
        &pool,
        "DELETE FROM project_members WHERE user_id = 'dev'".into(),
    )
    .await;

    assert_eq!(ask(&DEVELOPER).await, (Vec::new(), 0, 0));
    assert_eq!(ask(&OWNER).await.2, 2);
}

#[tokio::test]
async fn catches_up_after_more_changes_than_the_list_holds() {
    let pool = pool().await;
    let kept = BuildHistory::default();
    let times = (START - 90, Some(START - 60), Some(START - 30));
    add_build(&pool, 0, 0, "pr", "failed", times).await;
    assert_same_as_afresh(&pool, &kept, (90, 0), START, "the first build").await;

    for number in 1..=1_100 {
        add_build(&pool, number, number % APPS, "pr", "succeeded", times).await;
    }
    run(&pool, "DELETE FROM builds WHERE id = 'b0'".into()).await;

    assert_same_as_afresh(&pool, &kept, (90, 0), START, "many builds").await;
    let listed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM build_history_changes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(listed, 1_000);
}

#[tokio::test]
async fn waiting_builds_change_the_queue_but_not_the_history() {
    let pool = pool().await;
    let kept = BuildHistory::default();
    assert_same_as_afresh(&pool, &kept, (90, 0), START, "nothing").await;

    add_build(&pool, 1, 1, "pr", "queued", (START, None, None)).await;
    run(&pool, "UPDATE builds SET status = 'scheduled'".into()).await;
    run(&pool, "UPDATE builds SET status = 'assigned'".into()).await;

    let answer = load_build_insights(&pool, &kept, &OWNER, 90, 0, 200, START)
        .await
        .unwrap();
    assert_eq!(answer.queue.running, 1);
    let listed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM build_history_changes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(listed, 0);
}

#[tokio::test]
async fn kept_history_holds_through_rollbacks_and_clock_jumps() {
    let pool = pool().await;
    let kept = BuildHistory::default();
    let mut dice = Dice(11);
    let mut now = START;
    for number in 0..120 {
        let app = dice.below(APPS);
        let ended = now - dice.below(200 * DAY as u64) as i64;
        let times = (ended - 900, Some(ended - 600), Some(ended));
        add_build(&pool, number, app, "pr", "failed", times).await;
        let mut undone = pool.begin().await.unwrap();
        for sql in [
            "UPDATE builds SET status = 'expired', expired_from = 'succeeded'",
            "DELETE FROM builds WHERE build_number % 2 = 0",
        ] {
            sqlx::query(sql).execute(&mut *undone).await.unwrap();
        }
        undone.rollback().await.unwrap();
        match dice.below(8) {
            0 => now += 400 * DAY,
            1 => now -= 400 * DAY,
            2 => now += DAY,
            3 => now -= DAY,
            4 => run(&pool, "VACUUM".into()).await,
            _ => {}
        }
        assert_same_as_afresh(&pool, &kept, (90, 0), now, "a rollback").await;
    }
}

/// `sqlite3 oore.db ".restore ..."` works while the daemon runs.
#[tokio::test]
async fn kept_history_notices_a_backup_restored_underneath_it() {
    let pool = pool().await;
    let kept = BuildHistory::default();
    let times = (START - 90, Some(START - 60), Some(START - 30));
    add_build(&pool, 1, 1, "pr", "failed", times).await;
    let backup = pool.acquire().await.unwrap().serialize(None).await.unwrap();
    add_build(&pool, 2, 2, "pr", "failed", times).await;
    assert_same_as_afresh(&pool, &kept, (90, 0), START, "the lost build").await;

    let mut connection = pool.acquire().await.unwrap();
    connection.deserialize(None, backup, false).await.unwrap();
    drop(connection);
    // Takes the place in the list that the lost build had.
    add_build(&pool, 3, 3, "pr", "succeeded", times).await;

    assert_same_as_afresh(&pool, &kept, (90, 0), START, "the restore").await;
}
