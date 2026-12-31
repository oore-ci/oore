//! End-to-end checks of the API features agents rely on, against the real
//! router: instance meta, the served spec, log filters, the cross-app
//! pipeline list, build wait and the error envelope.

use std::time::{Duration, Instant};

use serde_json::Value;

struct Daemon {
    inner: crate::store::test_db::TestDaemon,
    owner: String,
    member: String,
}

impl std::ops::Deref for Daemon {
    type Target = crate::store::test_db::TestDaemon;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

fn marker(name: &str) -> String {
    format!(
        "[oore-step] {}",
        serde_json::json!({ "event": "start", "name": name })
    )
}

async fn daemon() -> Daemon {
    let inner = crate::store::test_db::TestDaemon::start_with_setup(
        &[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('owner', 'owner@example.com', 'owner', 'owner', 0, 0), \
                    ('dev', 'dev@example.com', 'dev', 'developer', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Kite', 'owner', 0, 0), ('p2', 'Coin', 'owner', 0, 0)",
            "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
             VALUES ('m1', 'p1', 'dev', 'viewer', 'owner', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'Release', 0, 0), ('pl2', 'p2', 'Release', 0, 0), \
                    ('pl3', 'p2', 'Nightly', 0, 0)",
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
               commit_sha, queued_at, created_at, updated_at) \
             VALUES ('b1', 'p1', 'pl1', 3, 'failed', 'manual', 'abc1234def', 0, 0, 100), \
                    ('b2', 'p1', 'pl1', 4, 'running', 'manual', 'fff0000aaa', 0, 0, 100)",
        ],
        Some(None),
    )
    .await;
    let log = [
        marker("checkout"),
        "Cloning into kite".to_string(),
        marker("build-1"),
        "Running Gradle task".to_string(),
        "warning: something".to_string(),
        "FAILURE: Build failed".to_string(),
        "done".to_string(),
    ];
    for (sequence, line) in log.iter().enumerate() {
        sqlx::query(
            "INSERT INTO build_logs (id, build_id, sequence, content, stream, created_at) \
             VALUES (?1, 'b1', ?2, ?3, 'stdout', 0)",
        )
        .bind(format!("l{sequence}"))
        .bind(sequence as i64)
        .bind(line)
        .execute(&inner.pool)
        .await
        .unwrap();
    }
    let owner = inner.session("owner").await;
    let member = inner.session("dev").await;
    Daemon {
        inner,
        owner,
        member,
    }
}

async fn get(daemon: &Daemon, token: Option<&str>, path: &str) -> (u16, Value) {
    daemon.inner.request("GET", token, path, None).await
}

#[tokio::test]
async fn meta_and_spec_are_public_and_version_needs_sign_in() {
    let daemon = daemon().await;
    let (status, meta) = get(&daemon, None, "/v1/meta").await;
    assert_eq!(status, 200, "{meta}");
    assert!(
        meta["features"]
            .as_array()
            .unwrap()
            .contains(&"diagnosis".into())
    );
    assert!(!meta["features"].as_array().unwrap().contains(&"mcp".into()));
    assert!(meta.get("version").is_none());
    assert!(meta["auth_mode"].is_string());

    sqlx::query(
        "INSERT INTO instance_preferences (id, key_storage_mode, mcp_enabled, created_at, updated_at) \
         VALUES (1, 'file', 1, 0, 0) ON CONFLICT(id) DO UPDATE SET mcp_enabled = 1",
    )
    .execute(&daemon.pool)
    .await
    .unwrap();
    let (_, meta) = get(&daemon, Some(&daemon.member), "/v1/meta").await;
    assert!(meta["features"].as_array().unwrap().contains(&"mcp".into()));
    assert!(meta["version"].is_string());

    let (status, spec) = get(&daemon, None, "/v1/openapi.json").await;
    assert_eq!(status, 200);
    assert!(spec["paths"]["/v1/builds/{build_id}/diagnosis"].is_object());
}

#[tokio::test]
async fn non_owners_cannot_turn_on_mcp() {
    let daemon = daemon().await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = 'dev'")
        .execute(&daemon.pool)
        .await
        .unwrap();
    let path = "/v1/settings/preferences";
    let body = serde_json::json!({ "key_storage_mode": "file", "mcp_enabled": true });
    let (status, error) = daemon
        .inner
        .request("PUT", Some(&daemon.member), path, Some(body.clone()))
        .await;
    assert_eq!(status, 403);
    assert_eq!(error["code"], "mcp_owner_required");
    assert_eq!(error["retryable"], false);

    let (status, preferences) = daemon
        .inner
        .request("PUT", Some(&daemon.owner), path, Some(body))
        .await;
    assert_eq!(status, 200);
    assert_eq!(preferences["preferences"]["mcp_enabled"], true);
}

#[tokio::test]
async fn logs_filter_by_step_search_and_tail_and_speak_plain_text() {
    let daemon = daemon().await;
    let (_, body) = get(
        &daemon,
        Some(&daemon.member),
        "/v1/builds/b1/logs?step=build-1",
    )
    .await;
    assert_eq!(body["total"], 5);
    assert_eq!(body["logs"][1]["content"], "Running Gradle task");

    let (_, body) = get(
        &daemon,
        Some(&daemon.member),
        "/v1/builds/b1/logs?search=failure&context=1",
    )
    .await;
    let lines: Vec<&str> = body["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|chunk| chunk["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        lines,
        ["warning: something", "FAILURE: Build failed", "done"]
    );

    let response = reqwest::Client::new()
        .get(format!("{}/v1/builds/b1/logs?tail=2", daemon.base))
        .bearer_auth(&daemon.member)
        .header("accept", "text/plain")
        .send()
        .await
        .unwrap();
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    assert_eq!(
        response.text().await.unwrap(),
        "FAILURE: Build failed\ndone\n"
    );

    let (status, error) = get(&daemon, Some(&daemon.member), "/v1/builds/b1/logs?tail=0").await;
    assert_eq!(status, 400);
    assert_eq!(error["code"], "invalid_input");
    assert!(error["hint"].is_string());
}

#[tokio::test]
async fn pipelines_list_across_apps_only_shows_readable_apps() {
    let daemon = daemon().await;
    let (_, all) = get(&daemon, Some(&daemon.owner), "/v1/pipelines?name=release").await;
    assert_eq!(all["total"], 2);
    assert_eq!(all["pipelines"][0]["project_name"], "Coin");
    assert_eq!(all["pipelines"][1]["project_name"], "Kite");
    let (_, mine) = get(&daemon, Some(&daemon.member), "/v1/pipelines").await;
    assert_eq!(mine["total"], 1);
    assert_eq!(mine["pipelines"][0]["id"], "pl1");

    let (_, builds) = get(
        &daemon,
        Some(&daemon.member),
        "/v1/builds?commit_sha=ABC1234",
    )
    .await;
    assert_eq!(builds["total"], 1);
    assert_eq!(builds["builds"][0]["id"], "b1");
}

#[tokio::test]
async fn diagnosis_answers_for_a_failed_build() {
    let daemon = daemon().await;
    let (status, diagnosis) = get(
        &daemon,
        Some(&daemon.member),
        "/v1/builds/b1/diagnosis?tail=2",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        diagnosis["log_tail"],
        serde_json::json!(["FAILURE: Build failed", "done"])
    );
    assert_eq!(diagnosis["log_tail_truncated"], true);
}

#[tokio::test]
async fn wait_answers_at_once_for_a_finished_build_and_when_the_build_changes() {
    let daemon = daemon().await;
    let started = Instant::now();
    let (status, _) = get(&daemon, Some(&daemon.member), "/v1/builds/b1?wait=30").await;
    assert_eq!(status, 200);
    assert!(started.elapsed() < Duration::from_secs(5));

    let (status, _) = get(
        &daemon,
        Some(&daemon.member),
        "/v1/builds/b2?wait=30&since_updated_at=50",
    )
    .await;
    assert_eq!(status, 200);
    assert!(started.elapsed() < Duration::from_secs(5));

    let started = Instant::now();
    let (status, _) = get(&daemon, Some(&daemon.member), "/v1/builds/b2?wait=1").await;
    assert_eq!(status, 200);
    assert!(started.elapsed() >= Duration::from_secs(1));

    let (status, error) = get(&daemon, Some(&daemon.member), "/v1/builds/b2?wait=61").await;
    assert_eq!(status, 400);
    assert_eq!(error["code"], "invalid_input");
}

#[tokio::test]
async fn invalid_bodies_name_the_rejected_field() {
    let daemon = daemon().await;
    let response = reqwest::Client::new()
        .put(format!("{}/v1/settings/preferences", daemon.base))
        .bearer_auth(&daemon.owner)
        .json(&serde_json::json!({ "mcp_enabled": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["code"], "invalid_request");
    assert_eq!(error["fields"][0]["path"], "key_storage_mode");
    assert_eq!(error["retryable"], false);

    let (status, error) = get(&daemon, None, "/v1/builds/b1").await;
    assert_eq!(status, 401);
    assert_eq!(error["code"], "missing_auth");
    assert!(error["hint"].as_str().unwrap().contains("Bearer"));
}

#[tokio::test]
async fn a_retried_rerun_with_the_same_key_starts_one_build() {
    let daemon = daemon().await;
    // A rerun needs the source the build came from.
    for statement in [
        "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
         VALUES ('i1', 'github', 'https://github.com', 'github_app', 'owner', 0, 0)",
        "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
         VALUES ('inst1', 'i1', '99', 'acme', 0, 0)",
        "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) \
         VALUES ('r1', 'inst1', '7', 'acme/app', 0, 0)",
        "UPDATE projects SET repository_id = 'r1' WHERE id = 'p1'",
        "UPDATE builds SET config_snapshot = '{\"repository_id\":\"r1\"}' WHERE id = 'b1'",
    ] {
        sqlx::query(statement).execute(&daemon.pool).await.unwrap();
    }
    let client = reqwest::Client::new();
    let rerun = |key: &'static str, body: &'static str| {
        client
            .post(format!("{}/v1/builds/b1/rerun", daemon.base))
            .bearer_auth(&daemon.owner)
            .header("idempotency-key", key)
            .header("content-type", "application/json")
            .body(body)
            .send()
    };
    let first = rerun("retry-1", "{}").await.unwrap();
    let first_status = first.status();
    assert!(first.headers().get("idempotent-replayed").is_none());
    let first_body: Value = first.json().await.unwrap();
    assert_eq!(first_status, 201, "{first_body}");

    let second = rerun("retry-1", "{}").await.unwrap();
    assert_eq!(second.status(), first_status);
    assert_eq!(second.headers()["idempotent-replayed"], "true");
    let second_body: Value = second.json().await.unwrap();
    assert_eq!(first_body, second_body);

    let builds: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM builds")
        .fetch_one(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(builds, 3, "the fixture has two; the retry adds none");

    let reused = rerun("retry-1", "{\"other\":true}").await.unwrap();
    assert_eq!(reused.status(), 409);
    let error: Value = reused.json().await.unwrap();
    assert_eq!(error["code"], "idempotency_key_reused");

    let invalid = rerun("has space", "{}").await.unwrap();
    assert_eq!(invalid.status(), 400);

    // Retrying one step reads the key too.
    let step = client
        .post(format!("{}/v1/builds/b1/retry-step", daemon.base))
        .bearer_auth(&daemon.owner)
        .header("idempotency-key", "has space")
        .json(&serde_json::json!({ "step": "publish-play" }))
        .send()
        .await
        .unwrap();
    let error: Value = step.json().await.unwrap();
    assert_eq!(error["code"], "invalid_idempotency_key");
}

/// Expiring signing files of two apps: one in each library and one on a
/// pipeline of each.
async fn add_expiring_signing(daemon: &Daemon) {
    let soon = crate::util::now_unix() + 5 * 86_400;
    for (project, pipeline) in [("p1", "pl1"), ("p2", "pl2")] {
        sqlx::query(
            "INSERT INTO project_signing_identities (id, project_id, name, kind, summary, \
             material_encrypted, created_at, updated_at) \
             VALUES ('id-' || ?1, ?1, 'Acme', 'ios_distribution', ?2, 'x', 0, 0)",
        )
        .bind(project)
        .bind(
            serde_json::json!({
                "expires_at": soon,
                "profiles": [{ "bundle_id": "com.acme", "expires_at": soon + 60 * 86_400 }],
            })
            .to_string(),
        )
        .execute(&daemon.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO pipeline_ios_signing_settings (id, pipeline_id, enabled, p12_expires_at, \
             created_at, updated_at) VALUES ('s-' || ?1, ?1, 1, 1, 0, 0)",
        )
        .bind(pipeline)
        .execute(&daemon.pool)
        .await
        .unwrap();
    }
}

async fn expiring_keys(daemon: &Daemon, token: &str, query: &str) -> Vec<String> {
    let (status, body) = get(daemon, Some(token), &format!("/v1/signing/expiring{query}")).await;
    assert_eq!(status, 200, "{body}");
    body["signing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["key"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn expiring_signing_shows_only_what_the_caller_may_see_in_each_app() {
    let daemon = daemon().await;
    add_expiring_signing(&daemon).await;

    assert_eq!(
        expiring_keys(&daemon, &daemon.owner, "").await,
        [
            "pipeline-certificate:pl1",
            "pipeline-certificate:pl2",
            "library-certificate:id-p1",
            "library-certificate:id-p2",
        ]
    );
    // A tester reads their app's library, not pipeline settings, and
    // nothing of an app they are not in.
    assert_eq!(
        expiring_keys(&daemon, &daemon.member, "").await,
        ["library-certificate:id-p1"]
    );
    sqlx::query("UPDATE project_members SET role = 'developer' WHERE user_id = 'dev'")
        .execute(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(
        expiring_keys(&daemon, &daemon.member, "").await,
        ["pipeline-certificate:pl1", "library-certificate:id-p1"]
    );

    let (_, wide) = get(
        &daemon,
        Some(&daemon.member),
        "/v1/signing/expiring?days=90",
    )
    .await;
    let profile = &wide["signing"][2];
    assert_eq!(profile["kind"], "profile");
    assert_eq!(profile["bundle_id"], "com.acme");
    assert_eq!(profile["identity_id"], "id-p1");
    assert_eq!(profile["name"], "Acme");
    assert!(profile.get("pipeline_id").is_none());

    // Signing that is off is not a problem to solve.
    sqlx::query("UPDATE pipeline_ios_signing_settings SET enabled = 0")
        .execute(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(
        expiring_keys(&daemon, &daemon.member, "").await,
        ["library-certificate:id-p1"]
    );

    let (status, _) = get(&daemon, Some(&daemon.owner), "/v1/signing/expiring?days=0").await;
    assert_eq!(status, 400);
    let (status, _) = get(&daemon, None, "/v1/signing/expiring").await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn only_admins_read_which_apps_a_person_can_open() {
    let daemon = daemon().await;
    let path = "/v1/users/dev/projects";

    let (status, apps) = get(&daemon, Some(&daemon.owner), path).await;
    assert_eq!(status, 200, "{apps}");
    assert_eq!(apps["all_projects"], false);
    assert_eq!(
        apps["projects"],
        serde_json::json!([{ "project_id": "p1", "project_name": "Kite", "role": "viewer" }])
    );
    // A person's own apps are in /v1/projects; this route is for managing people.
    for role in ["developer", "qa_viewer"] {
        sqlx::query("UPDATE users SET role = ?1 WHERE id = 'dev'")
            .bind(role)
            .execute(&daemon.pool)
            .await
            .unwrap();
        for path in [path, "/v1/users/owner/projects"] {
            let (status, _) = get(&daemon, Some(&daemon.member), path).await;
            assert_eq!(status, 403, "{role} {path}");
        }
    }
    // A stale role above what a QA viewer may do is shown as what it gives.
    sqlx::query("UPDATE project_members SET role = 'maintainer' WHERE user_id = 'dev'")
        .execute(&daemon.pool)
        .await
        .unwrap();
    let (_, apps) = get(&daemon, Some(&daemon.owner), path).await;
    assert_eq!(apps["projects"][0]["role"], "viewer");

    // A service account acts through tokens, which never administer an app.
    sqlx::query("UPDATE users SET role = 'developer', kind = 'service' WHERE id = 'dev'")
        .execute(&daemon.pool)
        .await
        .unwrap();
    let (_, apps) = get(&daemon, Some(&daemon.owner), path).await;
    assert_eq!(apps["projects"][0]["role"], "developer");

    let (_, apps) = get(&daemon, Some(&daemon.owner), "/v1/users/owner/projects").await;
    assert_eq!(apps["all_projects"], true);
    let (status, _) = get(&daemon, Some(&daemon.owner), "/v1/users/nobody/projects").await;
    assert_eq!(status, 404);

    let (_, users) = get(
        &daemon,
        Some(&daemon.owner),
        "/v1/users?sort=email&direction=asc",
    )
    .await;
    let counts: Vec<_> = users["users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|user| (user["id"].as_str().unwrap(), user["project_count"].as_i64()))
        .collect();
    assert_eq!(counts, [("dev", Some(1)), ("owner", Some(2))]);
}

#[tokio::test]
async fn refreshing_one_apps_vitals_needs_access_to_it() {
    let daemon = daemon().await;
    let refresh = |token: String, body: Option<Value>| {
        let daemon = &daemon;
        async move {
            daemon
                .inner
                .request("POST", Some(&token), "/v1/store-vitals/refresh", body)
                .await
        }
    };
    let nothing = serde_json::json!({ "total": 0, "read": 0, "failed": 0, "waiting": 0 });

    let one = serde_json::json!({ "project_id": "p1" });
    let (status, answer) = refresh(daemon.member.clone(), Some(one)).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["refresh"], nothing);
    let other = serde_json::json!({ "project_id": "p2" });
    let (status, _) = refresh(daemon.member.clone(), Some(other)).await;
    assert_eq!(status, 404);
    // As clients before this called it.
    let (status, answer) = refresh(daemon.member.clone(), None).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["refresh"], nothing);
    let (_, read) = get(&daemon, Some(&daemon.member), "/v1/store-vitals").await;
    assert!(read.get("refresh").is_none());
}

/// A token of the owner's that reaches only app `p1`.
async fn one_app_token(daemon: &Daemon) -> String {
    let body = serde_json::json!({
        "name": "one app", "role": "admin", "project_ids": ["p1"],
        "abilities": ["read", "build", "manage"],
    });
    let (status, created) = daemon
        .inner
        .request("POST", Some(&daemon.owner), "/v1/api-tokens", Some(body))
        .await;
    assert_eq!(status, 200, "{created}");
    created["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn an_api_token_can_follow_a_build_log() {
    let daemon = daemon().await;
    let token = one_app_token(&daemon).await;
    let follow = |build: &'static str| {
        reqwest::Client::new()
            .get(format!("{}/v1/builds/{build}/logs/stream", daemon.base))
            .bearer_auth(&token)
            .send()
    };
    let stream = follow("b1").await.unwrap();
    assert_eq!(stream.status(), 200);
    assert!(stream.text().await.unwrap().contains("FAILURE"));

    sqlx::query("UPDATE builds SET project_id = 'p2', pipeline_id = 'pl2' WHERE id = 'b2'")
        .execute(&daemon.pool)
        .await
        .unwrap();
    assert!(follow("b2").await.unwrap().status().is_client_error());
}

#[tokio::test]
async fn a_retried_request_keeps_the_limits_of_its_token() {
    let daemon = daemon().await;
    let token = one_app_token(&daemon).await;
    sqlx::query("UPDATE builds SET project_id = 'p2', pipeline_id = 'pl2' WHERE id = 'b1'")
        .execute(&daemon.pool)
        .await
        .unwrap();
    let refused = reqwest::Client::new()
        .post(format!("{}/v1/builds/b1/rerun", daemon.base))
        .bearer_auth(&token)
        .header("idempotency-key", "limits-1")
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert!(
        matches!(refused.status().as_u16(), 403 | 404),
        "{}",
        refused.status()
    );
}

#[tokio::test]
async fn interrupted_requests_release_their_key_at_the_next_start() {
    let pool = crate::store::test_db::pool().await;
    sqlx::query(
        "INSERT INTO idempotency_keys (scope_hash, body_hash, status, created_at) \
         VALUES ('interrupted', 'h', NULL, 10), ('answered', 'h', 201, 10), ('new', 'h', NULL, 20)",
    )
    .execute(&pool)
    .await
    .unwrap();
    crate::idempotency::release_interrupted_keys(&pool, 20)
        .await
        .unwrap();
    let left: Vec<String> =
        sqlx::query_scalar("SELECT scope_hash FROM idempotency_keys ORDER BY scope_hash")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(left, ["answered", "new"]);
}

#[tokio::test]
async fn a_token_limited_to_apps_cannot_create_one() {
    let daemon = daemon().await;
    let token = one_app_token(&daemon).await;
    let body = serde_json::json!({ "name": "New", "repository_id": "r1" });
    let (status, error) = daemon
        .inner
        .request("POST", Some(&token), "/v1/projects", Some(body))
        .await;
    assert_eq!(
        (status, &error["code"]),
        (403, &"token_limited_to_apps".into())
    );
}

#[tokio::test]
async fn an_admin_added_later_sees_and_reads_open_problems() {
    let daemon = daemon().await;
    sqlx::query(
        "INSERT INTO operator_incidents (id, deduplication_key, status, severity, reason, \
           resource_kind, resource_id, resource_name, repair_action, repair_url, \
           audience_resource, audience_action, first_occurrence_at, latest_occurrence_at, \
           occurrence_count, created_at, updated_at) \
         VALUES ('i1', 'k', 'open', 'warning', 'expiring', 'source', 's', 'GitLab', 'Replace', \
           '/', 'integrations', 'write', 0, 0, 1, 0, 0)",
    )
    .execute(&daemon.pool)
    .await
    .unwrap();
    let (_, list) = get(&daemon, Some(&daemon.owner), "/v1/operator-incidents").await;
    assert_eq!(list["incidents"][0]["id"], "i1");
    assert!(list["incidents"][0]["read_at"].is_null());

    let (status, read) = daemon
        .inner
        .request(
            "POST",
            Some(&daemon.owner),
            "/v1/operator-incidents/i1/read",
            None,
        )
        .await;
    assert_eq!(status, 200, "{read}");
    let (_, list) = get(&daemon, Some(&daemon.owner), "/v1/operator-incidents").await;
    assert!(list["incidents"][0]["read_at"].is_i64());
}

#[tokio::test]
async fn recent_feedback_is_not_crowded_out_by_apps_someone_cannot_see() {
    let daemon = daemon().await;
    sqlx::raw_sql(
        "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
           queued_at, created_at, updated_at) \
         VALUES ('other', 'p2', 'pl2', 1, 'succeeded', 'manual', 0, 0, 0); \
         INSERT INTO build_feedback (id, build_id, author_user_id, author_email, message, created_at) \
         VALUES ('mine', 'b1', 'dev', 'dev@example.com', 'Crashes', unixepoch() - 60); \
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100) \
         INSERT INTO build_feedback (id, build_id, author_user_id, author_email, message, created_at) \
         SELECT 'other-' || i, 'other', 'owner', 'owner@example.com', 'Hidden', unixepoch() FROM n",
    )
    .execute(&daemon.pool)
    .await
    .unwrap();
    let (status, recent) = get(&daemon, Some(&daemon.member), "/v1/feedback/recent").await;
    assert_eq!(status, 200, "{recent}");
    assert_eq!(recent["feedback"].as_array().unwrap().len(), 1, "{recent}");
}

#[tokio::test]
async fn recent_feedback_is_newest_first_and_ends_with_the_window() {
    let daemon = daemon().await;
    sqlx::raw_sql(
        "INSERT INTO build_feedback (id, build_id, author_user_id, author_email, message, created_at) \
         VALUES ('day', 'b2', 'dev', 'dev@example.com', 'm', unixepoch() - 86400), \
                ('now', 'b1', 'dev', 'dev@example.com', 'm', unixepoch() - 60), \
                ('old', 'b1', 'dev', 'dev@example.com', 'm', unixepoch() - 9 * 86400), \
                ('hour', 'b1', 'dev', 'dev@example.com', 'm', unixepoch() - 3600)",
    )
    .execute(&daemon.pool)
    .await
    .unwrap();
    for (path, expected) in [
        ("/v1/feedback/recent", vec!["now", "hour", "day"]),
        (
            "/v1/feedback/recent?days=10",
            vec!["now", "hour", "day", "old"],
        ),
    ] {
        let (status, recent) = get(&daemon, Some(&daemon.owner), path).await;
        assert_eq!(status, 200, "{recent}");
        let ids: Vec<&str> = recent["feedback"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["feedback"]["id"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(ids, expected, "{recent}");
    }
}

#[tokio::test]
async fn apps_are_listed_by_their_newest_build() {
    let daemon = daemon().await;
    sqlx::raw_sql(
        "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
         VALUES ('p3', 'New', 'owner', 20, 20); \
         INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
           queued_at, created_at, updated_at) \
         VALUES ('c1', 'p2', 'pl2', 1, 'succeeded', 'manual', 0, 50, 0), \
                ('c2', 'p2', 'pl3', 2, 'succeeded', 'manual', 0, 40, 0)",
    )
    .execute(&daemon.pool)
    .await
    .unwrap();
    let (status, list) = get(&daemon, Some(&daemon.owner), "/v1/projects?sort=activity").await;
    assert_eq!(status, 200, "{list}");
    let apps: Vec<(&str, Option<i64>)> = list["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|app| (app["id"].as_str().unwrap(), app["last_build_at"].as_i64()))
        .collect();
    // An app without builds counts from when it was added.
    assert_eq!(apps, [("p2", Some(50)), ("p3", None), ("p1", Some(0))]);
}

#[tokio::test]
async fn enabling_someone_who_never_signed_in_restores_the_invitation() {
    let daemon = daemon().await;
    sqlx::query(
        "INSERT INTO users (id, email, oidc_subject, role, status, created_at, updated_at) \
         VALUES ('new', 'new@example.com', 'pending-new', 'developer', 'disabled', 0, 0)",
    )
    .execute(&daemon.pool)
    .await
    .unwrap();
    for (user, before) in [("new", "invited"), ("dev", "active")] {
        sqlx::query("UPDATE users SET status = 'disabled' WHERE id = ?1")
            .bind(user)
            .execute(&daemon.pool)
            .await
            .unwrap();
        let (status, enabled) = daemon
            .inner
            .request(
                "POST",
                Some(&daemon.owner),
                &format!("/v1/users/{user}/enable"),
                None,
            )
            .await;
        assert_eq!(status, 200, "{enabled}");
        assert_eq!(enabled["user"]["status"], before);
    }
}

#[tokio::test]
async fn an_email_is_invited_once_however_it_is_capitalised() {
    let daemon = daemon().await;
    for (email, expected) in [("Dana@example.com", 201), ("dana@EXAMPLE.com", 409)] {
        let body = serde_json::json!({ "email": email, "role": "developer" });
        let (status, answer) = daemon
            .inner
            .request("POST", Some(&daemon.owner), "/v1/users/invite", Some(body))
            .await;
        assert_eq!(status, expected, "{answer}");
    }
}

#[tokio::test]
async fn an_empty_description_or_branch_clears_it() {
    let daemon = daemon().await;
    let patch = async |body: Value| {
        let (status, answer) = daemon
            .inner
            .request("PATCH", Some(&daemon.owner), "/v1/projects/p1", Some(body))
            .await;
        assert_eq!(status, 200, "{answer}");
        answer["project"].clone()
    };
    let set = patch(serde_json::json!({ "description": "Shop", "default_branch": "dev" })).await;
    assert_eq!(set["description"], "Shop");
    let cleared = patch(serde_json::json!({ "description": "", "default_branch": "" })).await;
    assert!(cleared["description"].is_null() && cleared["default_branch"].is_null());
}

#[tokio::test]
async fn a_page_from_another_site_cannot_sign_in_locally() {
    let daemon = daemon().await;
    let login = async |origin: Option<String>| {
        let mut request = reqwest::Client::new()
            .post(format!("{}/v1/auth/local/login", daemon.base))
            .json(&serde_json::json!({ "email": "owner@example.com" }));
        if let Some(origin) = origin {
            let host = origin.trim_start_matches("http://").to_string();
            request = request.header("origin", origin).header("host", host);
        }
        request.send().await.unwrap().status().as_u16()
    };
    assert_eq!(login(None).await, 200);
    assert_eq!(login(Some(daemon.base.clone())).await, 200);
    assert_eq!(login(Some("http://evil.example:8787".into())).await, 403);
}

#[tokio::test]
async fn a_token_for_one_app_cannot_delete_another_apps_pipeline() {
    let daemon = daemon().await;
    let client = reqwest::Client::new();
    let created: Value = client
        .post(format!("{}/v1/api-tokens", daemon.base))
        .bearer_auth(&daemon.owner)
        .json(&serde_json::json!({
            "name": "kite", "role": "admin", "abilities": ["read", "build", "manage"], "project_ids": ["p1"],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = created["token"].as_str().expect("a token").to_string();
    let delete = async |pipeline: &str| {
        client
            .delete(format!("{}/v1/pipelines/{pipeline}", daemon.base))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    assert_eq!(delete("pl3").await, 404);
    assert_eq!(delete("missing").await, 404);
}

#[tokio::test]
async fn a_rerun_of_a_held_build_is_held_again() {
    let daemon = daemon().await;
    for statement in [
        "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
         VALUES ('i1', 'github', 'https://github.com', 'github_app', 'owner', 0, 0)",
        "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
         VALUES ('inst1', 'i1', '99', 'acme', 0, 0)",
        "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) \
         VALUES ('r1', 'inst1', '7', 'acme/app', 0, 0)",
        "UPDATE projects SET repository_id = 'r1' WHERE id = 'p1'",
        // Its workflow asked for approval, and it was canceled while waiting.
        "UPDATE builds SET config_snapshot = '{\"repository_id\":\"r1\"}', status = 'canceled', \
           approval_requested_at = 1 WHERE id = 'b1'",
    ] {
        sqlx::query(statement).execute(&daemon.pool).await.unwrap();
    }
    let client = reqwest::Client::new();
    let rerun = client
        .post(format!("{}/v1/builds/b1/rerun", daemon.base))
        .bearer_auth(&daemon.owner)
        .send()
        .await
        .unwrap();
    assert_eq!(rerun.status(), 201);
    let held: Option<String> =
        sqlx::query_scalar("SELECT approval_state FROM builds WHERE id NOT IN ('b1', 'b2')")
            .fetch_one(&daemon.pool)
            .await
            .unwrap();
    assert_eq!(held.as_deref(), Some("pending"));
}

#[tokio::test]
async fn a_build_starts_only_from_a_full_commit() {
    let daemon = daemon().await;
    for statement in [
        "INSERT INTO integrations (id, provider, host_url, auth_mode, created_by, created_at, updated_at) \
         VALUES ('i1', 'github', 'https://github.com', 'github_app', 'owner', 0, 0)",
        "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
         VALUES ('inst1', 'i1', '99', 'acme', 0, 0)",
        "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, created_at, updated_at) \
         VALUES ('r1', 'inst1', '7', 'acme/app', 0, 0)",
        "UPDATE projects SET repository_id = 'r1' WHERE id = 'p1'",
    ] {
        sqlx::query(statement).execute(&daemon.pool).await.unwrap();
    }
    let client = reqwest::Client::new();
    for commit in ["main", "--upload-pack=x", "abc1234"] {
        let started = client
            .post(format!("{}/v1/projects/p1/builds", daemon.base))
            .bearer_auth(&daemon.owner)
            .json(&serde_json::json!({ "pipeline_id": "pl1", "commit_sha": commit }))
            .send()
            .await
            .unwrap();
        assert_eq!(started.status(), 400, "{commit}");
    }
}

/// Clients from before the field was dropped still send it, and pipelines
/// saved before every path was explicit still have it off in the database.
#[tokio::test]
async fn the_dropped_config_path_explicit_field_is_ignored_and_not_returned() {
    let daemon = daemon().await;
    let owner = Some(daemon.owner.as_str());
    let request = |method: &'static str, path: &'static str, body: Value| {
        daemon.inner.request(method, owner, path, Some(body))
    };
    for sent in [Value::Bool(true), Value::Bool(false), Value::Null] {
        let (status, answer) = request(
            "POST",
            "/v1/projects/p1/pipelines",
            serde_json::json!({
                "name": format!("Store {sent}"),
                "config_path": ".oore/store.yaml",
                "config_path_explicit": sent,
            }),
        )
        .await;
        assert_eq!(status, 201, "{answer}");
        assert_eq!(answer["pipeline"]["config_path"], ".oore/store.yaml");
        assert!(answer["pipeline"].get("config_path_explicit").is_none());
        let (status, answer) = request(
            "POST",
            "/v1/pipelines/validate",
            serde_json::json!({ "config_path": ".oore.yaml", "config_path_explicit": sent }),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
    }

    let explicit = "SELECT config_path_explicit FROM pipelines WHERE id = 'pl1'";
    let before: i64 = sqlx::query_scalar(explicit)
        .fetch_one(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(before, 0, "pl1 stands for a pipeline saved long ago");
    let (status, answer) = get(&daemon, owner, "/v1/pipelines/pl1").await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["pipeline"]["config_path"], ".oore.yml");
    assert!(answer["pipeline"].get("config_path_explicit").is_none());

    let (status, answer) = request(
        "PATCH",
        "/v1/pipelines/pl1",
        serde_json::json!({ "config_path": ".oore/qa.yaml", "config_path_explicit": false }),
    )
    .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["pipeline"]["config_path"], ".oore/qa.yaml");
    // The path a person chose is final: the repository scan leaves it alone.
    let after: i64 = sqlx::query_scalar(explicit)
        .fetch_one(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(after, 1);

    let (_, spec) = get(&daemon, None, "/v1/openapi.json").await;
    assert!(!spec.to_string().contains("config_path_explicit"));
}

/// Signing and uploads are set in the workflow file (#863). The routes that
/// set them on a pipeline must not come back by accident.
#[tokio::test]
async fn a_pipelines_own_signing_and_upload_routes_stay_gone() {
    let daemon = daemon().await;
    let owner = Some(daemon.owner.as_str());
    for (method, route) in [
        ("GET", "android-signing"),
        ("PUT", "android-signing"),
        ("GET", "ios-signing"),
        ("PUT", "ios-signing"),
        ("POST", "ios-signing/sync"),
        ("GET", "ios-signing/devices"),
        ("POST", "ios-signing/devices/register"),
        ("GET", "publish/app-store"),
        ("PUT", "publish/app-store"),
        ("GET", "publish/google-play"),
        ("PUT", "publish/google-play"),
        ("POST", "publish/google-play/test-credentials"),
    ] {
        let path = format!("/v1/pipelines/pl1/{route}");
        let body = (method != "GET").then(|| serde_json::json!({}));
        let (status, _) = daemon.inner.request(method, owner, &path, body).await;
        assert_eq!(status, 404, "{method} {path}");
    }
    let (status, _) = get(&daemon, owner, "/v1/pipelines/pl1/publish/readiness").await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_token_limited_to_apps_changes_nothing_that_reaches_every_app() {
    let daemon = daemon().await;
    let token = one_app_token(&daemon).await;
    sqlx::query(
        "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
         VALUES ('admin2', 'admin2@example.com', 'admin2', 'admin', 0, 0)",
    )
    .execute(&daemon.pool)
    .await
    .unwrap();
    let colleague = daemon.inner.session("admin2").await;
    let (_, other) = daemon
        .inner
        .request(
            "POST",
            Some(&colleague),
            "/v1/api-tokens",
            Some(serde_json::json!({ "name": "other", "role": "admin" })),
        )
        .await;
    let other_id = other["id"].as_str().expect("a token id").to_string();
    let runner = serde_json::json!({ "name": "mine", "labels": [], "capabilities": {} });
    let person = serde_json::json!({ "email": "new@example.com", "role": "admin" });
    let secret = serde_json::json!({ "name": "SHARED", "value": "x" });
    let group = serde_json::json!({ "name": "QA", "member_user_ids": [] });
    let revoke = format!("/v1/api-tokens/{other_id}");
    // Its own person's token for every app reaches further than it does.
    let (_, wide) = daemon
        .inner
        .request(
            "POST",
            Some(&daemon.owner),
            "/v1/api-tokens",
            Some(serde_json::json!({ "name": "wide", "role": "owner" })),
        )
        .await;
    let revoke_wider = format!(
        "/v1/api-tokens/{}",
        wide["id"].as_str().expect("a token id")
    );
    let value = serde_json::json!({ "value": "x" });
    let role = serde_json::json!({ "role": "viewer" });
    let (_, preferences) = get(
        &daemon,
        Some(&token),
        "/v1/users/me/notification-preferences",
    )
    .await;
    for (method, path, body) in [
        ("PUT", "/v1/secrets/SHARED", Some(value)),
        ("PATCH", "/v1/users/admin2/role", Some(role)),
        ("DELETE", "/v1/users/admin2", None),
        ("DELETE", revoke_wider.as_str(), None),
        (
            "PUT",
            "/v1/users/me/notification-preferences",
            Some(preferences["preferences"].clone()),
        ),
        ("POST", "/v1/runners/register", Some(runner.clone())),
        ("POST", "/v1/runners/invites", Some(runner)),
        ("POST", "/v1/users/invite", Some(person)),
        ("POST", "/v1/secrets", Some(secret)),
        ("POST", "/v1/tester-groups", Some(group)),
        ("POST", "/v1/system/update", None),
        ("GET", "/v1/credentials?apps=true", None),
        ("DELETE", revoke.as_str(), None),
    ] {
        let (status, error) = daemon.inner.request(method, Some(&token), path, body).await;
        assert_eq!(status, 403, "{method} {path}: {error}");
    }
    let runners: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runners")
        .fetch_one(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(runners, 0);
    // Its own app, and reading, still work.
    for path in ["/v1/projects/p1", "/v1/runners", "/v1/pipelines/pl1"] {
        let (status, body) = get(&daemon, Some(&token), path).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
}

#[tokio::test]
async fn taking_away_a_runner_that_built_ends_its_token() {
    let daemon = daemon().await;
    let runner = serde_json::json!({ "name": "mac", "labels": [], "capabilities": {} });
    let (status, registered) = daemon
        .inner
        .request(
            "POST",
            Some(&daemon.owner),
            "/v1/runners/register",
            Some(runner),
        )
        .await;
    assert_eq!(status, 200, "{registered}");
    let id = registered["runner"]["id"].as_str().unwrap().to_string();
    let token = registered["token"].as_str().unwrap().to_string();
    let heartbeat = async || {
        daemon
            .inner
            .request(
                "POST",
                Some(&token),
                &format!("/v1/runners/{id}/heartbeat"),
                Some(serde_json::json!({})),
            )
            .await
            .0
    };
    assert_ne!(heartbeat().await, 401);
    sqlx::query("UPDATE builds SET runner_id = ?1 WHERE id = 'b1'")
        .bind(&id)
        .execute(&daemon.pool)
        .await
        .unwrap();

    let (status, refused) = daemon
        .inner
        .request(
            "DELETE",
            Some(&daemon.owner),
            &format!("/v1/runners/{id}"),
            None,
        )
        .await;
    assert_eq!(
        (status, &refused["code"]),
        (409, &"runner_has_builds".into())
    );
    assert_eq!(heartbeat().await, 401);
}

#[tokio::test]
async fn a_read_only_token_changes_none_of_its_persons_own_settings() {
    let daemon = daemon().await;
    let body = serde_json::json!({ "name": "reader", "role": "admin", "abilities": ["read"] });
    let (status, created) = daemon
        .inner
        .request("POST", Some(&daemon.owner), "/v1/api-tokens", Some(body))
        .await;
    assert_eq!(status, 200, "{created}");
    let token = created["token"].as_str().unwrap().to_string();
    let (_, preferences) = get(
        &daemon,
        Some(&token),
        "/v1/users/me/notification-preferences",
    )
    .await;
    let subscription = serde_json::json!({
        "endpoint": "https://fcm.googleapis.com/fcm/send/abc",
        "p256dh": "BAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "auth": "AAAAAAAAAAAAAAAAAAAAAA",
    });
    for (method, path, body) in [
        (
            "PUT",
            "/v1/users/me/notification-preferences",
            Some(preferences["preferences"].clone()),
        ),
        ("POST", "/v1/users/me/digest/send", None),
        ("POST", "/v1/web-push/subscriptions", Some(subscription)),
        ("POST", "/v1/web-push/test", None),
        ("PUT", "/v1/projects/p1/favorite", None),
        ("DELETE", "/v1/projects/p1/favorite", None),
    ] {
        let (status, error) = daemon.inner.request(method, Some(&token), path, body).await;
        assert_eq!(status, 403, "{method} {path}: {error}");
    }
    let subscriptions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM web_push_subscriptions")
        .fetch_one(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(subscriptions, 0);
}

#[tokio::test]
async fn a_release_names_only_its_own_app_in_the_store() {
    let daemon = daemon().await;
    for statement in [
        "UPDATE builds SET status = 'succeeded' WHERE id = 'b1'",
        "INSERT INTO project_store_connections (id, project_id, store, service_account_secret, app_identifier, created_at, updated_at) \
         VALUES ('c1', 'p1', 'google_play', 'PLAY_KEY', 'com.kite.app', 0, 0)",
    ] {
        sqlx::query(statement).execute(&daemon.pool).await.unwrap();
    }
    let create = async |package: &str, track: &str| {
        let body = serde_json::json!({
            "build_id": "b1", "store": "google_play", "track": track,
            "package_name": package, "version_code": 3, "state": "paused",
        });
        daemon
            .inner
            .request("POST", Some(&daemon.owner), "/v1/releases", Some(body))
            .await
    };
    for (package, track) in [
        ("com.coin.app", "internal"),
        ("not a package", "internal"),
        ("com.kite.app", "not/a/track"),
    ] {
        let (status, answer) = create(package, track).await;
        assert_eq!(status, 400, "{package} {track}: {answer}");
    }
    let (status, answer) = create("com.kite.app", "internal").await;
    assert_eq!(status, 200, "{answer}");

    // With no package known for the app, the caller names none.
    sqlx::query("UPDATE project_store_connections SET app_identifier = NULL")
        .execute(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(create("com.coin.app", "internal").await.0, 400);
    sqlx::query("DELETE FROM project_store_connections")
        .execute(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(create("com.coin.app", "internal").await.0, 400);
}

#[tokio::test]
async fn releases_made_at_the_same_time_are_all_saved() {
    let daemon = daemon().await;
    for statement in [
        "UPDATE builds SET status = 'succeeded' WHERE id = 'b1'",
        "INSERT INTO project_store_connections (id, project_id, store, service_account_secret, app_identifier, created_at, updated_at) \
         VALUES ('c1', 'p1', 'google_play', 'PLAY_KEY', 'com.kite.app', 0, 0)",
    ] {
        sqlx::query(statement).execute(&daemon.pool).await.unwrap();
    }
    let made = futures_util::future::join_all((1..=30).map(|version| {
        let body = serde_json::json!({
            "build_id": "b1", "store": "google_play", "track": "internal",
            "package_name": "com.kite.app", "version_code": version, "state": "paused",
        });
        daemon
            .inner
            .request("POST", Some(&daemon.owner), "/v1/releases", Some(body))
    }))
    .await;
    for (status, answer) in made {
        assert_eq!(status, 200, "{answer}");
    }
}
