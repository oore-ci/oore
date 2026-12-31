//! Which machines may act as a runner, and on which builds.

use serde_json::{Value, json};

use super::create_invite;
use crate::artifacts::upload_tests::{World, world};

fn heartbeat() -> Value {
    json!({ "status": "online", "capabilities": { "os": "linux" } })
}

fn claim() -> Value {
    json!({ "protocol_version": oore_contract::RUNNER_PROTOCOL_VERSION })
}

/// Registers a Linux runner as the owner and returns its id and token.
async fn register(w: &World) -> (String, String) {
    let runner = json!({ "name": "Builder", "capabilities": { "os": "linux" } });
    let (status, made) = w
        .send("POST", &w.owner, "/v1/runners/register", runner)
        .await;
    assert_eq!(status, 200, "{made}");
    let id = made["runner"]["id"].as_str().unwrap().to_string();
    (id, made["token"].as_str().unwrap().to_string())
}

#[tokio::test]
async fn a_join_code_stops_working_when_the_account_that_made_it_is_disabled() {
    let w = world().await;
    let code = create_invite(&w.pool, "owner", 3600).await.unwrap().code;
    let join = async || {
        let runner = json!({ "code": code, "name": "Builder" });
        w.request("POST", None, "/v1/runners/join", Some(runner))
            .await
    };

    w.exec("UPDATE users SET status = 'disabled' WHERE id = 'owner'")
        .await;
    let (status, refused) = join().await;
    assert_eq!(
        (status, &refused["code"]),
        (401, &json!("invalid_join_code"))
    );
    let runners = w.texts("SELECT id FROM runners ORDER BY id").await;
    assert_eq!(runners, ["mac", "mini"]);

    // The refusal did not use the code up.
    w.exec("UPDATE users SET status = 'active' WHERE id = 'owner'")
        .await;
    assert_eq!(join().await.0, 200);
}

#[tokio::test]
async fn machines_that_send_one_join_code_at_once_add_one_runner() {
    let w = world().await;
    let code = create_invite(&w.pool, "owner", 3600).await.unwrap().code;
    let mut joining = tokio::task::JoinSet::new();
    for number in 0..8 {
        let request = w
            .client
            .post(format!("{}/v1/runners/join", w.base))
            .json(&json!({ "code": code, "name": format!("Builder {number}") }));
        joining.spawn(async move { request.send().await.unwrap().status().as_u16() });
    }
    let mut answers = joining.join_all().await;
    answers.sort_unstable();
    assert_eq!(answers, [200, 401, 401, 401, 401, 401, 401, 401]);
    let joined = w
        .texts("SELECT name FROM runners WHERE name LIKE 'Builder%'")
        .await;
    assert_eq!(joined.len(), 1, "{joined:?}");
}

#[tokio::test]
async fn a_removed_runner_is_signed_out_at_once() {
    let w = world().await;
    let (id, token) = register(&w).await;
    let runner = format!("/v1/runners/{id}");
    let beat = async || {
        let path = format!("{runner}/heartbeat");
        w.send("POST", &token, &path, heartbeat()).await.0
    };
    assert_eq!(beat().await, 200);

    let (status, answer) = w.request("DELETE", Some(&w.owner), &runner, None).await;
    assert_eq!(status, 204, "{answer}");

    assert_eq!(beat().await, 401);
    let path = format!("{runner}/claim");
    assert_eq!(w.send("POST", &token, &path, claim()).await.0, 401);
    assert_eq!(w.get(&w.owner, &runner).await.0, 404);
    let audited = w
        .texts(
            "SELECT action || ' ' || actor_id FROM audit_logs \
             WHERE resource_type = 'runner' ORDER BY id",
        )
        .await;
    assert_eq!(audited, ["runner_registered owner", "runner_deleted owner"]);
}

#[tokio::test]
async fn a_runner_that_builds_name_or_oore_manages_is_not_removed() {
    let w = world().await;
    w.exec(
        "INSERT INTO runners (id, name, token_hash, status, created_at, updated_at) \
         VALUES ('own', 'This machine', 'own', 'online', 0, 0)",
    )
    .await;
    let remove = async |runner: &str| {
        let path = format!("/v1/runners/{runner}");
        let (status, refused) = w.request("DELETE", Some(&w.owner), &path, None).await;
        (status, refused["code"].as_str().unwrap_or("").to_string())
    };
    let has_builds = (409, "runner_has_builds".to_string());

    assert_eq!(remove("mac").await, has_builds);
    // It stays in the list, but it is taken away: its token stops working.
    let build = "/v1/runners/mac/jobs/b1/status";
    let ended = json!({ "status": "succeeded" });
    assert_eq!(w.send("POST", "mac", build, ended).await.0, 401);
    // The history of an ended build still says which runner ran it.
    w.exec("UPDATE builds SET status = 'succeeded' WHERE id = 'b1'")
        .await;
    assert_eq!(remove("mac").await, has_builds);
    assert_eq!(
        remove("own").await,
        (409, "managed_runner_locked".to_string())
    );

    assert_eq!(w.get(&w.owner, "/v1/runners/mac").await.0, 200);
    assert_eq!(w.get(&w.owner, "/v1/runners/own").await.0, 200);
}

#[tokio::test]
async fn only_admins_add_change_or_remove_runners() {
    let w = world().await;
    let (id, _) = register(&w).await;
    let runner = &format!("/v1/runners/{id}");
    let lead = w.session("lead").await;
    let purge = &format!("{runner}/caches/purge");
    for (method, path, body) in [
        ("POST", "/v1/runners/register", json!({ "name": "Mine" })),
        ("POST", "/v1/runners/invites", json!({})),
        ("PATCH", runner, json!({ "custom_labels": ["release"] })),
        ("POST", purge, json!({})),
        ("DELETE", runner, json!({})),
    ] {
        for token in [&lead, "mac"] {
            let (status, answer) = w.send(method, token, path, body.clone()).await;
            let expected = if token == "mac" { 401 } else { 403 };
            assert_eq!(status, expected, "{method} {path}: {answer}");
        }
    }
    assert!(w.texts("SELECT id FROM runner_invites").await.is_empty());
    let runners = w
        .texts("SELECT name || custom_labels FROM runners ORDER BY name")
        .await;
    assert_eq!(runners, ["Builder[]", "mac[]", "mini[]"]);
}

/// Everything a runner sends about a build or reads for it.
fn calls() -> [(&'static str, &'static str, Value); 13] {
    let line = json!({ "sequence": 1, "content": "planted", "stream": "stdout" });
    let counts = json!({ "errors": 1, "warnings": 0, "infos": 0 });
    [
        ("GET", "", json!({})),
        ("POST", "/status", json!({ "status": "failed" })),
        ("POST", "/identity", json!({ "commit_title": "planted" })),
        ("POST", "/logs", json!({ "chunks": [line] })),
        (
            "POST",
            "/artifacts",
            json!({ "name": "planted.apk", "artifact_type": "apk" }),
        ),
        (
            "POST",
            "/test-results",
            json!({
                "step": "planted", "total": 1, "passed": 0, "failed": 1, "skipped": 0,
                "duration_ms": 1, "failures": [],
            }),
        ),
        (
            "POST",
            "/analysis",
            json!({ "counts": counts, "diagnostics": [] }),
        ),
        (
            "POST",
            "/publish-results",
            json!({
                "store": "google_play", "track": "production", "package_name": "com.planted",
                "version_code": 1, "status": "completed",
            }),
        ),
        ("GET", "/publish", json!({})),
        ("GET", "/secrets", json!({})),
        ("GET", "/android-signing", json!({})),
        ("GET", "/ios-signing", json!({})),
        ("GET", "/retry-artifacts", json!({})),
    ]
}

/// The build as a person sees it, and how much is stored about it.
async fn state_of(w: &World, build: &str) -> (Value, Vec<i64>) {
    let (status, answer) = w.get(&w.owner, &format!("/v1/builds/{build}")).await;
    assert_eq!(status, 200, "{answer}");
    let mut counts = Vec::new();
    for table in [
        "build_events",
        "build_logs",
        "artifacts",
        "build_test_summaries",
        "build_analyses",
        "releases",
    ] {
        let count = format!("SELECT COUNT(*) FROM {table} WHERE build_id = ?1");
        counts.push(
            sqlx::query_scalar(sqlx::AssertSqlSafe(count))
                .bind(build)
                .fetch_one(&w.pool)
                .await
                .unwrap(),
        );
    }
    (answer["build"].clone(), counts)
}

#[tokio::test]
async fn a_runner_reads_and_reports_only_on_builds_it_holds() {
    let w = world().await;
    let before = state_of(&w, "b1").await;
    for (method, path, body) in calls() {
        for runner in ["mini", "mac"] {
            // As itself, and in the name of the runner that holds the build.
            let path = format!("/v1/runners/{runner}/jobs/b1{path}");
            let (status, answer) = w.send(method, "mini", &path, body.clone()).await;
            assert_eq!(
                (status, &answer["code"]),
                (403, &json!("runner_mismatch")),
                "{method} {path}: {answer}"
            );
        }
    }
    assert_eq!(state_of(&w, "b1").await, before);
}

#[tokio::test]
async fn nothing_a_runner_sends_after_a_cancel_changes_the_build() {
    let w = world().await;
    let cancel = "/v1/builds/b1/cancel";
    let (status, answer) = w.request("POST", Some(&w.owner), cancel, None).await;
    assert_eq!(status, 200, "{answer}");
    let canceled = state_of(&w, "b1").await;
    assert_eq!(canceled.0["status"], "canceled");

    for (method, path, body) in calls() {
        let path = format!("/v1/runners/mac/jobs/b1{path}");
        let (status, answer) = w.send(method, "mac", &path, body).await;
        assert!([403, 409].contains(&status), "{method} {path}: {answer}");
    }
    let done = json!({ "status": "succeeded" });
    let path = "/v1/runners/mac/jobs/b1/status";
    assert_eq!(w.send("POST", "mac", path, done).await.0, 403);

    assert_eq!(state_of(&w, "b1").await, canceled);
}

#[tokio::test]
async fn labels_an_admin_adds_pick_the_builds_and_outlive_the_next_heartbeat() {
    let w = world().await;
    let (id, token) = register(&w).await;
    let runner = &format!("/v1/runners/{id}");
    w.exec(
        "INSERT INTO builds (id, project_id, pipeline_id, build_number, trigger_type, \
            config_snapshot, queued_at, created_at, updated_at, status) \
         VALUES ('release', 'p1', 'pl1', 9, 'manual', \
            '{\"repository_id\":\"repo1\",\"runs_on\":[\"linux\",\"release\"]}', 0, 0, 0, 'queued')",
    )
    .await;
    let next = async || {
        let path = format!("{runner}/heartbeat");
        let (status, answer) = w.send("POST", &token, &path, heartbeat()).await;
        assert_eq!(status, 200, "{answer}");
        let path = format!("{runner}/claim");
        let (status, answer) = w.send("POST", &token, &path, claim()).await;
        assert_eq!(status, 200, "{answer}");
        answer["job"]["build_id"].clone()
    };

    assert_eq!(next().await, Value::Null);
    let labels = json!({ "custom_labels": ["release"] });
    let (status, answer) = w.send("PATCH", &w.owner, runner, labels).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(next().await, "release");
}
