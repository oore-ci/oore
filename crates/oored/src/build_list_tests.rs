//! `GET /v1/builds` by status and branch, against the real router: every page
//! equals a cut from the whole filtered and sorted set, for each kind of
//! caller.

use crate::store::test_db::TestDaemon;

const STATUSES: [&str; 4] = ["succeeded", "failed", "timed_out", "running"];
const BRANCHES: [Option<&str>; 3] = [Some("main"), Some("develop"), None];

struct Build {
    id: String,
    app: &'static str,
    status: &'static str,
    branch: Option<&'static str>,
    actor: &'static str,
    created_at: i64,
}

/// 180 builds, up to seven in the same second, with ids out of time order.
fn builds() -> Vec<Build> {
    (0..180_usize)
        .map(|i| Build {
            id: format!("b{:03}", (i * 77) % 180),
            app: ["p1", "p2", "p2"][i / 2 % 3],
            status: STATUSES[i * i % 11 % 4],
            branch: BRANCHES[i / 5 % 3],
            actor: ["dev@example.com", "octocat"][i / 3 % 2],
            created_at: 1_000 + (i / 7) as i64,
        })
        .collect()
}

async fn daemon(builds: &[Build]) -> TestDaemon {
    let daemon = TestDaemon::start_with_setup(
        &[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('owner', 'owner@example.com', 'owner', 'owner', 0, 0), \
                    ('dev', 'dev@example.com', 'dev', 'developer', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Kite', 'owner', 0, 0), ('p2', 'Coin', 'owner', 0, 0)",
            "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
             VALUES ('m1', 'p1', 'dev', 'developer', 'owner', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('p1', 'p1', 'Release', 0, 0), ('p2', 'p2', 'Release', 0, 0)",
        ],
        Some(None),
    )
    .await;
    for (number, build) in builds.iter().enumerate() {
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, branch, \
               trigger_type, trigger_actor, queued_at, created_at, updated_at) \
             VALUES (?1, ?2, ?2, ?3, ?4, ?5, 'manual', ?6, ?7, ?7, ?7)",
        )
        .bind(&build.id)
        .bind(build.app)
        .bind(number as i64 + 1)
        .bind(build.status)
        .bind(build.branch)
        .bind(build.actor)
        .bind(build.created_at)
        .execute(&daemon.pool)
        .await
        .unwrap();
    }
    daemon
}

async fn page(daemon: &TestDaemon, token: &str, query: &str) -> (Vec<String>, i64) {
    let (status, body) = daemon.get(token, &format!("/v1/builds?{query}")).await;
    assert_eq!(status, 200, "{query}: {body}");
    let ids = body["builds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|build| build["id"].as_str().unwrap().to_string())
        .collect();
    (ids, body["total"].as_i64().unwrap())
}

#[tokio::test]
async fn status_and_branch_pages_are_cuts_of_the_whole_list() {
    let builds = builds();
    let daemon = daemon(&builds).await;
    let owner = daemon.session("owner").await;
    let member = daemon.session("dev").await;
    let (status, created) = daemon
        .request(
            "POST",
            Some(&owner),
            "/v1/api-tokens",
            Some(serde_json::json!({
                "name": "one app", "role": "admin", "project_ids": ["p1"],
                "abilities": ["read"],
            })),
        )
        .await;
    assert_eq!(status, 200, "{created}");
    let one_app = created["token"].as_str().unwrap();

    type Keep = fn(&Build) -> bool;
    let status_filters: [(&str, Keep); 5] = [
        ("", |_| true),
        ("&status=failed", |b| b.status == "failed"),
        ("&status=failed,timed_out", |b| {
            ["failed", "timed_out"].contains(&b.status)
        }),
        ("&status=timed_out,failed,,failed,nonsense", |b| {
            ["failed", "timed_out"].contains(&b.status)
        }),
        ("&status=,", |_| false),
    ];
    let filters: [(&str, Keep); 7] = [
        ("", |_| true),
        ("&branch=main", |b| b.branch == Some("main")),
        ("&project_id=p2", |b| b.app == "p2"),
        ("&actor=octocat&branch=develop", |b| {
            b.actor == "octocat" && b.branch == Some("develop")
        }),
        ("&mine=true", |b| b.actor == "dev@example.com"),
        ("&created_after=1005&created_before=1020", |b| {
            (1005..1020).contains(&b.created_at)
        }),
        ("&q=main", |b| b.branch == Some("main")),
    ];

    for (token, sees_all) in [(&*owner, true), (&*member, false), (one_app, false)] {
        for (status, status_keeps) in status_filters {
            for (filter, keeps) in filters {
                // Only the developer has builds of their own.
                if filter == "&mine=true" && token != member {
                    continue;
                }
                let mut whole: Vec<&Build> = builds
                    .iter()
                    .filter(|b| (sees_all || b.app == "p1") && status_keeps(b) && keeps(b))
                    .collect();
                whole.sort_by_key(|b| (b.created_at, &b.id));
                for direction in ["asc", "desc"] {
                    if direction == "desc" {
                        whole.reverse();
                    }
                    for (limit, offset) in [(5, 0), (7, 9), (200, 0), (5, 400)] {
                        let query = format!(
                            "direction={direction}&limit={limit}&offset={offset}{status}{filter}"
                        );
                        let expected: Vec<&str> = whole
                            .iter()
                            .skip(offset)
                            .take(limit)
                            .map(|b| &*b.id)
                            .collect();
                        let (ids, total) = page(&daemon, token, &query).await;
                        assert_eq!(ids, expected, "{query}");
                        assert_eq!(total as usize, whole.len(), "{query}");
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn several_statuses_keep_other_sorts_and_the_largest_offset() {
    let builds = builds();
    let daemon = daemon(&builds).await;
    let owner = daemon.session("owner").await;

    let mut by_status: Vec<&Build> = builds
        .iter()
        .filter(|b| ["failed", "timed_out"].contains(&b.status))
        .collect();
    by_status.sort_by_key(|b| (b.status, &b.id));
    let (ids, total) = page(
        &daemon,
        &owner,
        "status=failed,timed_out&sort=status&direction=asc&limit=20&offset=10",
    )
    .await;
    let expected: Vec<&str> = by_status[10..30].iter().map(|b| &*b.id).collect();
    assert_eq!(ids, expected);
    assert_eq!(total as usize, by_status.len());

    let (ids, total) = page(
        &daemon,
        &owner,
        &format!("status=failed,timed_out&offset={}", i64::MAX),
    )
    .await;
    assert!(ids.is_empty());
    assert_eq!(total as usize, by_status.len());
}
