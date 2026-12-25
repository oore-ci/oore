use std::time::Duration;

use axum::http::HeaderMap;
use oore_contract::{BuildApprovalState, BuildStatus};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use super::{MAX_CLAIM_HOLD, claim_hold};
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
    let (status, created) = daemon
        .request(
            "POST",
            Some(&session),
            "/v1/projects/p1/builds",
            Some(json!({ "pipeline_id": "pl1", "commit_sha": "a".repeat(40) })),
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
