use std::time::Duration;

use axum::http::HeaderMap;
use oore_contract::{BuildApprovalState, BuildStatus};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use super::{MAX_CLAIM_HOLD, claim_hold, claim_next_build, requeue_unconfirmed_claim};
use crate::builds::{record_build_approval, transition_build};
use crate::store::test_db::TestDaemon;
use crate::token::hash_token;

const SEED: &[&str] = &[
    "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
     VALUES ('u1', 'owner@example.com', 'sub', 'owner', 0, 0)",
    "INSERT INTO integrations (id, provider, auth_mode, created_by, created_at, updated_at) \
     VALUES ('i1', 'local_git', 'local_path', 'u1', 0, 0)",
    "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
     VALUES ('inst1', 'i1', '1', 'acme', 0, 0)",
    "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, html_url, created_at, updated_at) \
     VALUES ('repo1', 'inst1', '1', 'acme/app', 'file:///oore-no-such-repository', 0, 0)",
    "INSERT INTO projects (id, name, created_by, repository_id, created_at, updated_at) \
     VALUES ('p1', 'App', 'u1', 'repo1', 0, 0)",
    "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) VALUES ('pl1', 'p1', 'main', 0, 0)",
];

async fn add_runner(daemon: &TestDaemon, id: &str) {
    sqlx::query(
        "INSERT INTO runners (id, name, token_hash, status, capabilities, labels, created_at, updated_at) \
         VALUES (?1, ?1, ?2, 'online', '{}', '[\"macos\"]', 0, 0)",
    )
    .bind(id)
    .bind(hash_token(id))
    .execute(&daemon.pool)
    .await
    .unwrap();
}

/// Writes a build without telling the held claims.
async fn insert_build(daemon: &TestDaemon, id: &str, number: i64, columns: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO builds (id, project_id, pipeline_id, build_number, trigger_type, config_snapshot, \
             queued_at, created_at, updated_at, status, approval_state) \
         VALUES (?1, 'p1', 'pl1', ?2, 'manual', '{{\"repository_id\":\"repo1\"}}', ?2, 0, 0, {columns})"
    )))
    .bind(id)
    .bind(number)
    .execute(&daemon.pool)
    .await
    .unwrap();
}

/// Claims as `runner`, letting the backend hold the claim for `wait` seconds.
fn claim(
    daemon: &TestDaemon,
    runner: &str,
    wait: u64,
) -> impl Future<Output = Value> + Send + 'static {
    let request = daemon
        .client
        .post(format!("{}/v1/runners/{runner}/claim", daemon.base))
        .bearer_auth(runner)
        .header("prefer", format!("wait={wait}"))
        .json(&json!({ "protocol_version": oore_contract::RUNNER_PROTOCOL_VERSION }));
    async move {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        response.json::<Value>().await.unwrap()["job"].clone()
    }
}

/// Lets claims reach the backend. A claim that is slower still finds the
/// build, so the result does not depend on this time.
async fn let_claims_open() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[test]
fn only_a_runner_that_asks_is_held_and_never_past_the_limit() {
    let hold = |value: &str| {
        let mut headers = HeaderMap::new();
        headers.insert("prefer", value.parse().unwrap());
        claim_hold(&headers)
    };
    assert_eq!(claim_hold(&HeaderMap::new()), Duration::ZERO);
    assert_eq!(hold("wait=5"), Duration::from_secs(5));
    assert_eq!(hold("respond-async, wait=5"), Duration::from_secs(5));
    assert_eq!(hold("wait=86400"), MAX_CLAIM_HOLD);
    for ignored in ["wait=-1", "wait=soon", "return=minimal", "await=5"] {
        assert_eq!(hold(ignored), Duration::ZERO, "{ignored}");
    }
}

#[tokio::test]
async fn a_held_claim_gets_a_build_that_becomes_ready() {
    let daemon =
        TestDaemon::start_with_setup(SEED, Some(Some(oore_contract::SetupState::Ready))).await;
    add_runner(&daemon, "mac").await;
    let session = daemon.session("u1").await;

    // Triggered by a person.
    let held = tokio::spawn(claim(&daemon, "mac", 10));
    let_claims_open().await;
    // A commit is built only from a branch of the repository that has it.
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    let commit = git(&["rev-parse", "HEAD"]);
    sqlx::query("UPDATE integration_repositories SET html_url = ?1")
        .bind(repo.path().to_str().unwrap())
        .execute(&daemon.pool)
        .await
        .unwrap();
    let (status, created) = daemon
        .request(
            "POST",
            Some(&session),
            "/v1/projects/p1/builds",
            Some(json!({ "pipeline_id": "pl1", "commit_sha": commit, "branch": "main" })),
        )
        .await;
    assert_eq!(status, 201, "{created}");
    let id = created["build"]["id"].as_str().unwrap().to_string();
    assert_eq!(held.await.unwrap()["build_id"], id.as_str());
    let events: Vec<String> =
        sqlx::query_scalar("SELECT to_status FROM build_events WHERE build_id = ?1 ORDER BY rowid")
            .bind(&id)
            .fetch_all(&daemon.pool)
            .await
            .unwrap();
    assert_eq!(events, ["queued", "scheduled", "assigned"]);
    transition_build(&daemon.pool, &id, BuildStatus::Canceled, None, None)
        .await
        .unwrap();

    // Approved by a maintainer.
    insert_build(&daemon, "gated", 10, "'queued', 'pending'").await;
    let held = tokio::spawn(claim(&daemon, "mac", 10));
    let_claims_open().await;
    let decision = BuildApprovalState::Approved;
    record_build_approval(&daemon.pool, "gated", "lead", decision, None, 0)
        .await
        .unwrap();
    assert_eq!(held.await.unwrap()["build_id"], "gated");

    // Its pipeline allows one build at a time, and that one ended.
    sqlx::query("UPDATE pipelines SET concurrency = '{\"max_concurrent\":1}'")
        .execute(&daemon.pool)
        .await
        .unwrap();
    insert_build(&daemon, "next", 11, "'queued', NULL").await;
    add_runner(&daemon, "idle").await;
    let held = tokio::spawn(claim(&daemon, "idle", 10));
    let_claims_open().await;
    transition_build(&daemon.pool, "gated", BuildStatus::Canceled, None, None)
        .await
        .unwrap();
    assert_eq!(held.await.unwrap()["build_id"], "next");

    // Taken back from a runner that never started it.
    let held = tokio::spawn(claim(&daemon, "mac", 10));
    let_claims_open().await;
    transition_build(&daemon.pool, "next", BuildStatus::Queued, None, None)
        .await
        .unwrap();
    assert_eq!(held.await.unwrap()["build_id"], "next");
}

#[tokio::test]
async fn many_held_claims_take_each_build_once() {
    let daemon = TestDaemon::start(SEED).await;
    // More than there are database connections, which a held claim must not
    // keep.
    let mut held = JoinSet::new();
    for number in 0..30 {
        let runner = format!("mac{number}");
        add_runner(&daemon, &runner).await;
        held.spawn(claim(&daemon, &runner, 3));
    }
    let_claims_open().await;
    for number in 1..=3 {
        insert_build(&daemon, &format!("b{number}"), number, "'queued', NULL").await;
    }
    super::wake_held_claims();

    let mut claimed: Vec<String> = held
        .join_all()
        .await
        .iter()
        .filter_map(|job| job["build_id"].as_str().map(str::to_owned))
        .collect();
    claimed.sort();
    assert_eq!(claimed, ["b1", "b2", "b3"]);
}

#[tokio::test]
async fn a_build_its_runner_does_not_confirm_goes_to_the_next_one() {
    let daemon = TestDaemon::start(SEED).await;
    for runner in ["gone", "mac"] {
        add_runner(&daemon, runner).await;
    }
    insert_build(&daemon, "b1", 1, "'queued', NULL").await;
    let grant = async || {
        sqlx::query_scalar::<_, String>("SELECT signing_token_hash FROM builds WHERE id = 'b1'")
            .fetch_one(&daemon.pool)
            .await
            .unwrap()
    };
    let start = async |runner: &str| {
        daemon
            .client
            .post(format!(
                "{}/v1/runners/{runner}/jobs/b1/status",
                daemon.base
            ))
            .bearer_auth(runner)
            .json(&json!({ "status": "running" }))
            .send()
            .await
            .unwrap()
            .status()
    };

    // The first runner goes away with the answer.
    assert_eq!(claim(&daemon, "gone", 5).await["build_id"], "b1");
    let first = grant().await;
    let held = tokio::spawn(claim(&daemon, "mac", 10));
    let_claims_open().await;
    requeue_unconfirmed_claim(&daemon.pool, "b1", &first).await;
    assert_eq!(held.await.unwrap()["build_id"], "b1");
    // It comes back late and must not start the build a second time.
    assert_eq!(start("gone").await, 403);

    // Nor may a runner that still has the build from an earlier claim get it
    // for another of its slots.
    requeue_unconfirmed_claim(&daemon.pool, "b1", &grant().await).await;
    let still_running = ["b1".to_string()];
    let next = claim_next_build(&daemon.pool, "gone", &still_running).await;
    assert!(next.unwrap().is_none());
    assert_eq!(claim(&daemon, "mac", 0).await["build_id"], "b1");

    // The check for the first claim leaves the second alone, and a confirmed
    // build stays where it is.
    requeue_unconfirmed_claim(&daemon.pool, "b1", &first).await;
    assert_eq!(start("mac").await, 200);
    requeue_unconfirmed_claim(&daemon.pool, "b1", &grant().await).await;
    let status: String = sqlx::query_scalar("SELECT status FROM builds WHERE id = 'b1'")
        .fetch_one(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(status, "running");
}

#[tokio::test]
async fn a_commit_that_no_branch_has_is_not_built() {
    let daemon =
        TestDaemon::start_with_setup(SEED, Some(Some(oore_contract::SetupState::Ready))).await;
    let session = daemon.session("u1").await;
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    let on_main = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "-q", "--detach"]);
    git(&["commit", "-q", "--allow-empty", "-m", "on no branch"]);
    let elsewhere = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "-q", "main"]);
    sqlx::query("UPDATE integration_repositories SET html_url = ?1")
        .bind(repo.path().to_str().unwrap())
        .execute(&daemon.pool)
        .await
        .unwrap();

    let start = async |body: Value| {
        daemon
            .request("POST", Some(&session), "/v1/projects/p1/builds", Some(body))
            .await
    };
    for body in [
        json!({ "pipeline_id": "pl1", "commit_sha": elsewhere, "branch": "main" }),
        json!({ "pipeline_id": "pl1", "commit_sha": elsewhere }),
    ] {
        let (status, answer) = start(body.clone()).await;
        assert_eq!(status, 400, "{body}: {answer}");
    }
    let built: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM builds")
        .fetch_one(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(built, 0);
    let (status, answer) =
        start(json!({ "pipeline_id": "pl1", "commit_sha": on_main, "branch": "main" })).await;
    assert_eq!(status, 201, "{answer}");
}
