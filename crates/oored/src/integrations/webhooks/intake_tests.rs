//! What a webhook must bring to be taken in, and which of those taken in
//! start a build.

use serde_json::{Value, json};

use super::*;
use crate::store::test_db::{TestDaemon, pool_with_sql};

const KEY: [u8; 32] = [7; 32];

/// The source `src` with the repositories 7 (`acme/app`) and 8 (`acme/other`).
/// It has no credentials, so nothing here asks a provider for anything.
const GITLAB_SOURCE: &[&str] = &[
    "INSERT INTO instance_preferences (id, key_storage_mode, runtime_mode, created_at, updated_at) \
     VALUES (1, 'file', 'remote', 0, 0) ON CONFLICT(id) DO UPDATE SET runtime_mode = 'remote'",
    "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
     VALUES ('u1', 'owner@example.com', 'sub', 'owner', 0, 0)",
    "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
     VALUES ('src', 'gitlab', 'https://gitlab.example.com', 'personal_token', 'u1', 0, 0)",
    "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
     VALUES ('ins', 'src', '1', 'acme', 0, 0)",
    "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) \
     VALUES ('app', 'ins', '7', 'acme/app', 0, 0), ('other', 'ins', '8', 'acme/other', 0, 0)",
];

/// Gives `repository` the webhook secret `secret`. The secrets differ in every
/// test, because the daemon keeps the ones it has read for a while.
async fn set_secret(daemon: &TestDaemon, repository: &str, secret: &str) {
    sqlx::query(
        "INSERT INTO integration_repository_webhook_secrets \
         (repository_id, encrypted_secret, created_at, updated_at) VALUES (?1, ?2, 0, 0)",
    )
    .bind(repository)
    .bind(crypto::encrypt(secret, &KEY).unwrap())
    .execute(&daemon.pool)
    .await
    .unwrap();
}

/// A push to the project `project`, as GitLab words it.
fn push(project: i64, branch: &str, sha: &str) -> Value {
    json!({
        "object_kind": "push",
        "ref": format!("refs/heads/{branch}"),
        "before": "b".repeat(40),
        "after": sha,
        "checkout_sha": sha,
        "project": { "id": project },
        "commits": [],
        "total_commits_count": 0,
    })
}

/// Delivers `body` as GitLab does; returns the status and the answer.
async fn deliver(
    daemon: &TestDaemon,
    secret: &str,
    delivery: Option<&str>,
    body: impl Into<reqwest::Body>,
) -> (u16, Value) {
    let mut request = daemon
        .client
        .post(format!("{}/v1/webhooks/gitlab", daemon.base))
        .header("x-gitlab-token", secret)
        .header("x-gitlab-event", "Push Hook")
        .body(body);
    if let Some(delivery) = delivery {
        request = request.header("idempotency-key", delivery);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn kept(daemon: &TestDaemon) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM integration_webhooks")
        .fetch_one(&daemon.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_secret_opens_only_the_repository_it_was_made_for() {
    let daemon = TestDaemon::start(GITLAB_SOURCE).await;
    set_secret(&daemon, "app", "own-app").await;
    set_secret(&daemon, "other", "own-other").await;
    let body = push(8, "main", "abc").to_string();

    let (status, answer) = deliver(&daemon, "own-app", Some("d1"), body.clone()).await;
    assert_eq!((status, &answer["code"]), (401, &json!("invalid_token")));
    assert_eq!(kept(&daemon).await, 0);

    let (status, answer) = deliver(&daemon, "own-other", Some("d1"), body).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(kept(&daemon).await, 1);
}

#[tokio::test]
async fn a_replaced_secret_stops_working_at_once() {
    let daemon = TestDaemon::start(GITLAB_SOURCE).await;
    let owner = daemon.session("u1").await;
    let make_secret = async || {
        let path = "/v1/integration-repositories/app/gitlab-webhook-secret";
        let (status, answer) = daemon.request("POST", Some(&owner), path, None).await;
        assert_eq!(status, 200, "{answer}");
        answer["webhook_secret"].as_str().unwrap().to_string()
    };
    let body = push(7, "main", "abc").to_string();

    let old = make_secret().await;
    assert_eq!(
        deliver(&daemon, &old, Some("d1"), body.clone()).await.0,
        200
    );
    let new = make_secret().await;
    assert_eq!(
        deliver(&daemon, &old, Some("d2"), body.clone()).await.0,
        401
    );
    assert_eq!(deliver(&daemon, &new, Some("d2"), body).await.0, 200);
}

#[tokio::test]
async fn a_malformed_body_is_refused_and_not_kept() {
    let daemon = TestDaemon::start(GITLAB_SOURCE).await;
    set_secret(&daemon, "app", "malformed").await;
    for body in ["", "{\"project\": {\"id\": 7}", "payload=%7B%7D"] {
        let (status, answer) = deliver(&daemon, "malformed", Some("d1"), body).await;
        assert_eq!(
            (status, &answer["code"]),
            (400, &json!("invalid_payload")),
            "{body}"
        );
    }
    // JSON that names no project belongs to no repository.
    for body in [
        "[]",
        "{\"project\": null}",
        "{\"project\": {\"id\": \" \"}}",
    ] {
        let (status, _) = deliver(&daemon, "malformed", Some("d1"), body).await;
        assert_eq!(status, 401, "{body}");
    }
    assert_eq!(kept(&daemon).await, 0);
}

#[tokio::test]
async fn a_webhook_over_one_megabyte_is_refused() {
    let daemon = TestDaemon::start(GITLAB_SOURCE).await;
    set_secret(&daemon, "app", "large").await;
    let body = |size: usize| {
        let start = "{\"project\":{\"id\":7},\"text\":\"";
        format!("{start}{}\"}}", "x".repeat(size - start.len() - 2))
    };

    let (status, answer) = deliver(&daemon, "large", Some("d1"), body(1_048_577)).await;
    assert_eq!(
        (status, &answer["code"]),
        (413, &json!("payload_too_large"))
    );
    let (status, answer) = deliver(&daemon, "large", Some("d1"), body(1_048_576)).await;
    assert_eq!(status, 200, "{answer}");
}

#[tokio::test]
async fn a_webhook_is_refused_while_external_access_is_off() {
    let daemon = TestDaemon::start(GITLAB_SOURCE).await;
    set_secret(&daemon, "app", "local").await;
    sqlx::query("UPDATE instance_preferences SET runtime_mode = 'local'")
        .execute(&daemon.pool)
        .await
        .unwrap();
    let body = push(7, "main", "abc").to_string();
    let (status, answer) = deliver(&daemon, "local", Some("d1"), body).await;
    assert_eq!((status, &answer["code"]), (403, &json!("mode_restricted")));
    assert_eq!(kept(&daemon).await, 0);
}

#[tokio::test]
async fn a_delivery_without_an_id_is_known_by_its_body() {
    let daemon = TestDaemon::start(GITLAB_SOURCE).await;
    set_secret(&daemon, "app", "nameless").await;
    let first = push(7, "main", "abc").to_string();
    let second = push(7, "main", "def").to_string();

    let (status, answer) = deliver(&daemon, "nameless", None, first.clone()).await;
    assert_eq!((status, &answer["duplicate"]), (200, &Value::Null));
    let (status, answer) = deliver(&daemon, "nameless", None, second).await;
    assert_eq!((status, &answer["duplicate"]), (200, &Value::Null));
    let (status, answer) = deliver(&daemon, "nameless", None, first).await;
    assert_eq!((status, &answer["duplicate"]), (200, &json!(true)));
    assert_eq!(kept(&daemon).await, 2);
}

/// Before `Idempotency-Key`, GitLab gave every webhook an event sets off the
/// same `X-Gitlab-Event-UUID`.
#[tokio::test]
async fn two_sources_may_hear_of_the_same_event() {
    let daemon = TestDaemon::start(GITLAB_SOURCE).await;
    for sql in [
        "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
         VALUES ('src2', 'gitlab', 'https://gitlab.example.com', 'personal_token', 'u1', 0, 0)",
        "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
         VALUES ('ins2', 'src2', '1', 'acme', 0, 0)",
        "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) \
         VALUES ('app2', 'ins2', '7', 'acme/app', 0, 0)",
    ] {
        sqlx::query(sql).execute(&daemon.pool).await.unwrap();
    }
    set_secret(&daemon, "app", "first-source").await;
    set_secret(&daemon, "app2", "second-source").await;
    let body = push(7, "main", "abc").to_string();
    for secret in ["first-source", "second-source"] {
        let (status, answer) = deliver(&daemon, secret, Some("same"), body.clone()).await;
        assert_eq!((status, &answer["duplicate"]), (200, &Value::Null));
    }
    assert_eq!(kept(&daemon).await, 2);
}

/// `GITLAB_SOURCE`, or the same at `provider`, with the app `p1` of
/// `acme/app`: the pipeline `main` builds pushes to `main`, `releases` pushes
/// to `release/*`, and `requests` pull and merge requests.
/// No file can have their path, so their trigger settings apply.
async fn linked(provider: &str) -> sqlx::SqlitePool {
    let pool = pool_with_sql(GITLAB_SOURCE).await;
    sqlx::query("UPDATE integrations SET provider = ?1")
        .bind(provider)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO projects (id, name, repository_id, created_by, created_at, updated_at) \
         VALUES ('p1', 'App', 'app', 'u1', 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    for (pipeline, on) in [
        ("main", r#"{"events":["push"],"branches":["main"]}"#),
        (
            "releases",
            r#"{"events":["push"],"branches":["release/*"]}"#,
        ),
        ("requests", r#"{"events":["pull_request"]}"#),
    ] {
        sqlx::query(
            "INSERT INTO pipelines (id, project_id, name, config_path, trigger_config, created_at, updated_at) \
             VALUES (?1, 'p1', ?1, '../none.yaml', ?2, 0, 0)",
        )
        .bind(pipeline)
        .bind(on)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool
}

/// Works on one stored webhook of `source`. Returns what became of it and
/// the pipelines it built, sorted.
async fn work_on(
    pool: &sqlx::SqlitePool,
    source: &str,
    event: &str,
    payload: &Value,
) -> (String, Vec<String>) {
    let id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO integration_webhooks (id, integration_id, provider_delivery_id, event_type, \
           payload, received_at, processing_started_at, processing_attempts) \
         VALUES (?1, ?2, ?1, ?3, ?4, 0, 0, 1)",
    )
    .bind(&id)
    .bind(source)
    .bind(event)
    .bind(payload.to_string())
    .execute(pool)
    .await
    .unwrap();
    process_claimed_webhook(pool, &KEY, &id).await.unwrap();
    let status = sqlx::query_scalar("SELECT status FROM integration_webhooks WHERE id = ?1")
        .bind(&id)
        .fetch_one(pool)
        .await
        .unwrap();
    let built = sqlx::query_scalar(
        "SELECT pipeline_id FROM builds WHERE webhook_id = ?1 ORDER BY pipeline_id",
    )
    .bind(&id)
    .fetch_all(pool)
    .await
    .unwrap();
    (status, built)
}

fn outcome(status: &str, built: &[&str]) -> (String, Vec<String>) {
    let built = built.iter().map(|name| name.to_string()).collect();
    (status.to_string(), built)
}

#[tokio::test]
async fn a_push_builds_only_the_pipelines_that_name_its_branch() {
    let pool = linked("gitlab").await;
    for (branch, built) in [
        ("feature/login", &[][..]),
        ("mainline", &[]),
        ("release/2.0", &["releases"]),
        ("main", &["main"]),
    ] {
        assert_eq!(
            work_on(&pool, "src", "Push Hook", &push(7, branch, "abc")).await,
            outcome("processed", built),
            "{branch}"
        );
    }
    // The repository next to it has no app.
    assert_eq!(
        work_on(&pool, "src", "Push Hook", &push(8, "main", "abc")).await,
        outcome("processed", &[])
    );
}

fn merge_request(action: &str, source_project: Value, oldrev: Option<&str>) -> Value {
    let mut payload = json!({
        "project": { "id": 7 },
        "object_attributes": {
            "iid": 3,
            "action": action,
            "source_branch": "feature",
            "target_branch": "main",
            "source_project_id": source_project,
            "target_project_id": 7,
            "last_commit": { "id": "abc" },
        },
    });
    if let Some(oldrev) = oldrev {
        payload["object_attributes"]["oldrev"] = oldrev.into();
    }
    payload
}

#[tokio::test]
async fn a_merge_request_is_built_again_only_for_new_commits() {
    let pool = linked("gitlab").await;
    let work_on = async |payload| work_on(&pool, "src", "Merge Request Hook", &payload).await;
    assert_eq!(
        work_on(merge_request("open", json!(7), None)).await,
        outcome("processed", &["requests"])
    );
    // Someone edits the title or a label: GitLab sends no `oldrev`.
    assert_eq!(
        work_on(merge_request("update", json!(7), None)).await,
        outcome("ignored", &[])
    );
    assert_eq!(
        work_on(merge_request("update", json!(7), Some("before"))).await,
        outcome("processed", &["requests"])
    );
}

/// The provider names no source repository once a fork is deleted.
#[tokio::test]
async fn a_request_from_a_deleted_fork_is_not_built() {
    let gitlab = linked("gitlab").await;
    let payload = merge_request("reopen", Value::Null, None);
    assert_eq!(
        work_on(&gitlab, "src", "Merge Request Hook", &payload).await,
        outcome("ignored", &[])
    );

    let github = linked("github").await;
    let pull_request = |head_repository: Value| {
        json!({
            "action": "reopened",
            "number": 3,
            "repository": { "id": 7, "full_name": "acme/app" },
            "pull_request": {
                "head": { "ref": "feature", "sha": "abc", "repo": head_repository },
                "base": { "ref": "main", "sha": "def", "repo": { "id": 7 } },
            },
        })
    };
    assert_eq!(
        work_on(&github, "src", "pull_request", &pull_request(Value::Null)).await,
        outcome("ignored", &[])
    );
    assert_eq!(
        work_on(
            &github,
            "src",
            "pull_request",
            &pull_request(json!({ "id": 7 }))
        )
        .await,
        outcome("processed", &["requests"])
    );
}

/// `linked("github")` with a finished build of `main`, whose checks on GitHub
/// are 500 (Android) and 501 (iOS), and a second app `src2` on GitHub.
async fn with_checks() -> sqlx::SqlitePool {
    let pool = linked("github").await;
    for sql in [
        "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
         VALUES ('src2', 'github', 'https://github.com', 'github_app', 'u1', 0, 0)",
        "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, commit_sha, \
           branch, config_snapshot, queued_at, created_at, updated_at) \
         VALUES ('b1', 'p1', 'main', 1, 'failed', 'webhook', 'abc', 'main', \
           '{\"repository_id\":\"app\",\"repo_url\":\"https://gitlab.example.com/acme/app.git\"}', 0, 0, 0)",
        "INSERT INTO scm_check_runs (pipeline_id, commit_sha, platform, external_id, build_id, updated_at) \
         VALUES ('main', 'abc', 'android', '500', 'b1', 0), ('main', 'abc', 'ios', '501', 'b1', 0)",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool
}

fn rerun(check: i64, repository: i64) -> Value {
    json!({
        "action": "rerequested",
        "check_run": { "id": check },
        "repository": { "id": repository, "full_name": "acme/app" },
        "sender": { "login": "octocat" },
    })
}

#[tokio::test]
async fn re_running_all_checks_of_a_build_builds_its_commit_once() {
    let pool = with_checks().await;
    assert_eq!(
        work_on(&pool, "src", "check_run", &rerun(500, 7)).await,
        outcome("processed", &["main"])
    );
    assert_eq!(
        work_on(&pool, "src", "check_run", &rerun(501, 7)).await,
        outcome("ignored", &[])
    );
}

#[tokio::test]
async fn a_check_is_re_run_only_for_its_own_repository_and_source() {
    let pool = with_checks().await;
    for (source, check, repository) in [("src2", 500, 7), ("src", 500, 8), ("src", 502, 7)] {
        assert_eq!(
            work_on(&pool, source, "check_run", &rerun(check, repository)).await,
            outcome("ignored", &[]),
            "{source} {check} {repository}"
        );
    }
}
