//! End-to-end tests of `/mcp` on a real daemon router.

use serde_json::{Value, json};

pub(super) struct Daemon {
    http: reqwest::Client,
    inner: crate::store::test_db::TestDaemon,
    pub(super) dev: String,
    qa: String,
    outsider: String,
}

impl std::ops::Deref for Daemon {
    type Target = crate::store::test_db::TestDaemon;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

pub(super) async fn daemon() -> Daemon {
    let inner = crate::store::test_db::TestDaemon::start(&[
        "INSERT INTO external_access_network_settings (id, public_url, allowed_origins_json, created_at, updated_at) \
         VALUES (1, 'https://ci.example.com', '[\"https://app.example.com\"]', 0, 0)",
        "INSERT INTO users (id, email, oidc_subject, display_name, role, created_at, updated_at) \
         VALUES ('dev', 'dev@example.com', 'dev', NULL, 'developer', 0, 0), \
                ('qa', 'qa@example.com', 'qa', NULL, 'qa_viewer', 0, 0), \
                ('out', 'out@example.com', 'out', NULL, 'developer', 0, 0)",
        "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
         VALUES ('p1', 'Kite', 'dev', 0, 0), ('p2', 'Secret', 'out', 0, 0)",
        "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
         VALUES ('m1', 'p1', 'dev', 'developer', 'dev', 0, 0), \
                ('m2', 'p1', 'qa', 'viewer', 'dev', 0, 0), \
                ('m3', 'p2', 'out', 'developer', 'out', 0, 0)",
        "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
         VALUES ('pl1', 'p1', 'Android', 0, 0), ('pl2', 'p2', 'Android', 0, 0)",
        "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
           queued_at, created_at, updated_at, notified_status, config_snapshot, step_results) \
         VALUES ('b1', 'p1', 'pl1', 12, 'failed', 'manual', 0, 0, 0, 'failed', '{\"big\":\"snapshot\"}', \
                 '[{\"name\":\"Install\",\"status\":\"succeeded\",\"started_at\":0,\"finished_at\":1,\"duration_ms\":1},\
                   {\"name\":\"Build Android\",\"status\":\"failed\",\"exit_code\":1,\"started_at\":1,\"finished_at\":2,\"duration_ms\":1}]'), \
                ('b2', 'p2', 'pl2', 1, 'succeeded', 'manual', 0, 0, 0, 'succeeded', '{}', NULL)",
        "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
           queued_at, created_at, updated_at) \
         VALUES ('b3', 'p1', 'pl1', 13, 'running', 'manual', 0, 0, 0)",
        "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, created_at) \
         VALUES ('a1', 'b1', 'app.apk', 'apk', 'builds/b1/app.apk', 0)",
        "INSERT INTO build_logs (id, build_id, sequence, stream, content, created_at) VALUES \
           ('l0', 'b1', 0, 'stdout', '[oore-step] {\"event\":\"start\",\"name\":\"Install\",\"command\":\"x\"}', 0), \
           ('l1', 'b1', 1, 'stdout', 'fetching packages', 0), \
           ('l2', 'b1', 2, 'stdout', '[oore-step] {\"event\":\"start\",\"name\":\"Build Android\",\"command\":\"x\"}', 0), \
           ('l3', 'b1', 3, 'stdout', 'FAILURE: Build failed with an exception.', 0), \
           ('l4', 'b1', 4, 'stdout', '* What went wrong:', 0), \
           ('l5', 'b1', 5, 'stdout', 'Execution failed for task :app:mergeReleaseResources.', 0)",
    ])
    .await;
    let dev = inner.session("dev").await;
    let qa = inner.session("qa").await;
    let outsider = inner.session("out").await;
    Daemon {
        // Shared by all requests: making a client reads the root certificates.
        http: reqwest::Client::new(),
        inner,
        dev,
        qa,
        outsider,
    }
}

/// Turns MCP on.
async fn enable(pool: &sqlx::SqlitePool) {
    sqlx::query(
        "INSERT INTO instance_preferences (id, created_at, updated_at, mcp_enabled) VALUES (1, 0, 0, 1) \
         ON CONFLICT(id) DO UPDATE SET mcp_enabled = 1",
    )
    .execute(pool)
    .await
    .unwrap();
}

const VERSION: &str = "2026-07-28";

pub(super) fn rpc(method: &str, params: Value) -> Value {
    let mut params = params;
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
}

pub(super) async fn post(
    http: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    body: &Value,
) -> reqwest::Response {
    let method = body["method"].as_str().unwrap_or_default().to_string();
    let mut request = http
        .post(format!("{base}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", VERSION)
        .header("mcp-method", method)
        .json(body);
    if let Some(name) = body["params"]["name"].as_str() {
        request = request.header("mcp-name", name);
    }
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request.send().await.unwrap()
}

/// The listed tool with this name.
fn listed_tool<'a>(reply: &'a Value, name: &str) -> &'a Value {
    reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == name)
        .unwrap()
}

/// The JSON-RPC answer, from a JSON or an event-stream body.
pub(super) async fn answer(response: reqwest::Response) -> Value {
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {text}");
    if let Ok(value) = serde_json::from_str(&text) {
        return value;
    }
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
        .find(|value| value.get("id").is_some())
        .unwrap_or_else(|| panic!("no JSON-RPC answer in {text}"))
}

/// Asks as an MCP client would: at `/mcp`, or through `oore mcp` when
/// `OORE_BRIDGE` is the path of an `oore`, so both are held to these tests.
async fn ask(d: &Daemon, token: &str, body: &Value) -> Value {
    match std::env::var_os("OORE_BRIDGE") {
        Some(oore) => through_bridge(&oore, d, token, body).await,
        None => answer(post(&d.http, &d.base, Some(token), body).await).await,
    }
}

async fn through_bridge(oore: &std::ffi::OsStr, d: &Daemon, token: &str, body: &Value) -> Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempfile::tempdir().unwrap();
    let mut bridge = tokio::process::Command::new(oore)
        .arg("mcp")
        .env_clear()
        .env("HOME", home.path())
        .env("OORE_CONFIG_FILE", home.path().join("config.json"))
        .env("OORE_URL", &d.base)
        .env("OORE_TOKEN", token)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = bridge.stdin.take().unwrap();
    stdin
        .write_all(format!("{body}\n").as_bytes())
        .await
        .unwrap();
    let mut lines = BufReader::new(bridge.stdout.take().unwrap()).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        let message: Value = serde_json::from_str(&line).unwrap();
        if message.get("id").is_some() {
            return message;
        }
    }
    panic!("`oore mcp` ended without an answer")
}

async fn call(d: &Daemon, token: &str, tool: &str, arguments: Value) -> Value {
    let body = rpc("tools/call", json!({"name": tool, "arguments": arguments}));
    let reply = ask(d, token, &body).await;
    reply
        .get("result")
        .cloned()
        .unwrap_or_else(|| panic!("no result: {reply}"))
}

fn tool_names(reply: &Value) -> Vec<String> {
    reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn mcp_is_hidden_until_an_owner_turns_it_on() {
    let d = daemon().await;
    let body = rpc("tools/list", json!({}));
    assert_eq!(
        post(&d.http, &d.base, Some(&d.dev), &body).await.status(),
        404
    );

    enable(&d.pool).await;
    let anonymous = post(&d.http, &d.base, None, &body).await;
    assert_eq!(anonymous.status(), 401);
    assert!(anonymous.headers().contains_key("www-authenticate"));
    let bad = post(&d.http, &d.base, Some("not-a-token"), &body).await;
    assert_eq!(bad.status(), 401);
    assert_eq!(
        post(&d.http, &d.base, Some(&d.dev), &body).await.status(),
        200
    );
}

#[tokio::test]
async fn browsers_from_another_origin_are_refused() {
    let d = daemon().await;
    enable(&d.pool).await;
    let body = rpc("tools/list", json!({}));
    let send = |origin: String, host: Option<&str>| {
        let mut request = reqwest::Client::new()
            .post(format!("{}/mcp", d.base))
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", VERSION)
            .header("mcp-method", "tools/list")
            .header("origin", origin)
            .bearer_auth(&d.dev)
            .json(&body);
        if let Some(host) = host {
            request = request.header("host", host);
        }
        async move { request.send().await.unwrap().status().as_u16() }
    };
    assert_eq!(send("https://evil.example".into(), None).await, 403);
    assert_eq!(send("null".into(), None).await, 403);
    // DNS rebinding: the page's own name now points at this daemon.
    assert_eq!(
        send("http://evil.example".into(), Some("evil.example")).await,
        403
    );
    assert_eq!(send(d.base.clone(), None).await, 200);
    assert_eq!(send("https://ci.example.com".into(), None).await, 200);
    assert_eq!(send("https://app.example.com".into(), None).await, 200);
}

#[tokio::test]
async fn wrong_arguments_are_refused_not_ignored() {
    let d = daemon().await;
    enable(&d.pool).await;
    for (tool, arguments, expected) in [
        (
            "list_builds",
            json!({"brunch": "main"}),
            "There is no argument brunch",
        ),
        (
            "list_builds",
            json!({"status": "exploded"}),
            "status must be one of queued",
        ),
        (
            "list_builds",
            json!({"limit": 5000}),
            "limit must be at most 200",
        ),
        ("get_build", json!({}), "build_id is required"),
    ] {
        let result = call(&d, &d.dev, tool, arguments).await;
        assert_eq!(result["isError"], true, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(expected), "{text}");
        assert!(text.contains("invalid_arguments"));
    }
    let prompt = rpc("prompts/get", json!({"name": "diagnose_build"}));
    let reply = post(&d.http, &d.base, Some(&d.dev), &prompt)
        .await
        .text()
        .await
        .unwrap();
    assert!(reply.contains("build is required"), "{reply}");
}

#[tokio::test]
async fn too_many_calls_are_refused_per_caller() {
    let d = daemon().await;
    enable(&d.pool).await;
    // Straight to `/mcp`: a bridge process for each of these takes seconds.
    let body = rpc(
        "tools/call",
        json!({"name": "list_builds", "arguments": {"limit": 0}}),
    );
    for _ in 0..super::MAX_CALLS {
        answer(post(&d.http, &d.base, Some(&d.dev), &body).await).await;
    }
    let refused = call(&d, &d.dev, "get_build", json!({"build_id": "b1"})).await;
    assert_eq!(refused["isError"], true);
    let text = refused["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("rate_limited"), "{text}");
    // Someone else is not held up, and neither is a token of the same person.
    let other = call(&d, &d.qa, "get_build", json!({"build_id": "b1"})).await;
    assert_eq!(other["structuredContent"]["id"], "b1");
    let token = token_with(&d, &d.dev, json!(["read"])).await;
    let other = call(&d, &token, "get_build", json!({"build_id": "b1"})).await;
    assert_eq!(other["structuredContent"]["id"], "b1");
}

#[tokio::test]
async fn older_clients_can_initialize() {
    let d = daemon().await;
    enable(&d.pool).await;
    let response = reqwest::Client::new()
        .post(format!("{}/mcp", d.base))
        .header("accept", "application/json, text/event-stream")
        .bearer_auth(&d.dev)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                       "clientInfo": {"name": "legacy", "version": "1"}}
        }))
        .send()
        .await
        .unwrap();
    let reply = answer(response).await;
    assert_eq!(reply["result"]["serverInfo"]["name"], "oore");
    assert!(reply["result"]["capabilities"]["tools"].is_object());

    let list = reqwest::Client::new()
        .post(format!("{}/mcp", d.base))
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .bearer_auth(&d.dev)
        .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .send()
        .await
        .unwrap();
    assert!(tool_names(&answer(list).await).contains(&"diagnose_build".to_string()));
}

#[tokio::test]
async fn tools_are_listed_by_what_the_caller_may_do() {
    let d = daemon().await;
    enable(&d.pool).await;
    let body = rpc("tools/list", json!({}));
    let dev = tool_names(&ask(&d, &d.dev, &body).await);
    for name in [
        "list_apps",
        "get_build_logs",
        "diagnose_build",
        "run_build",
        "wait_for_build",
    ] {
        assert!(
            dev.contains(&name.to_string()),
            "{name} missing from {dev:?}"
        );
    }
    let qa = tool_names(&ask(&d, &d.qa, &body).await);
    assert!(qa.contains(&"get_build".to_string()));
    assert!(!qa.contains(&"run_build".to_string()));
    assert!(!qa.contains(&"cancel_build".to_string()));

    let listed = ask(&d, &d.dev, &body).await;
    let get_build = listed_tool(&listed, "get_build");
    assert_eq!(get_build["annotations"]["readOnlyHint"], true);
    let cancel = listed_tool(&listed, "cancel_build");
    assert_eq!(cancel["annotations"]["destructiveHint"], true);
    // It makes a link anyone can use, so it is not a read-only tool.
    let link = listed_tool(&listed, "get_install_link");
    assert_eq!(link["annotations"]["readOnlyHint"], false);
}

#[tokio::test]
async fn read_tools_answer_small_and_respect_access() {
    let d = daemon().await;
    enable(&d.pool).await;

    let apps = call(&d, &d.dev, "list_apps", json!({})).await;
    let names: Vec<&str> = apps["structuredContent"]["apps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|app| app["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["Kite"]);

    // Apps and pipelines can be named instead of using IDs.
    let builds = call(
        &d,
        &d.dev,
        "list_builds",
        json!({"app": "kite", "pipeline": "Android"}),
    )
    .await;
    let builds = builds["structuredContent"]["builds"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(builds.len(), 2);
    let failed = builds.iter().find(|build| build["id"] == "b1").unwrap();
    assert_eq!(failed["failed_step"], "Build Android");

    let build = call(&d, &d.dev, "get_build", json!({"build_id": "b1"})).await;
    assert_eq!(build["isError"], false);
    assert!(build["structuredContent"].get("config_snapshot").is_none());
    assert_eq!(
        build["structuredContent"]["steps"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Another app's build is the API's 404, not a leak.
    let other = call(&d, &d.dev, "get_build", json!({"build_id": "b2"})).await;
    assert_eq!(other["isError"], true);
    let error: Value = serde_json::from_str(other["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(error["status"], 404);
    let other = call(&d, &d.outsider, "get_build", json!({"build_id": "b1"})).await;
    assert_eq!(other["isError"], true);

    let logs = call(
        &d,
        &d.dev,
        "get_build_logs",
        json!({"build_id": "b1", "step": "Build Android", "search": "wrong"}),
    )
    .await;
    assert_eq!(
        logs["structuredContent"]["lines"],
        json!(["4 * What went wrong:"])
    );

    let diagnosis = call(&d, &d.dev, "diagnose_build", json!({"build_id": "b1"})).await;
    let diagnosis = &diagnosis["structuredContent"];
    assert_eq!(diagnosis["failed_step"]["name"], "Build Android");
    assert_eq!(diagnosis["failed_step"]["exit_code"], 1);
    let tail = diagnosis["log_tail"].as_array().unwrap();
    assert_eq!(tail.first().unwrap(), "== step started: Build Android");
    assert!(diagnosis["hint"].is_object(), "{diagnosis}");
}

/// What a failed tool call says.
fn failure(result: &Value) -> Value {
    assert_eq!(result["isError"], true, "{result}");
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn whoami_says_what_the_token_may_do() {
    let d = daemon().await;
    enable(&d.pool).await;
    let made: Value = reqwest::Client::new()
        .post(format!("{}/v1/api-tokens", d.base))
        .bearer_auth(&d.dev)
        .json(&json!({
            "name": "agent", "abilities": ["build", "release_operate", "release_manage"],
            "approval_abilities": ["release_operate", "release_manage"], "project_ids": ["p1"],
            "expires_at": 4_102_444_800_i64,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let me = call(&d, made["token"].as_str().unwrap(), "whoami", json!({})).await;
    assert_eq!(
        me["structuredContent"],
        json!({
            "email": "dev@example.com",
            "role": "developer",
            "token": {
                "name": "agent",
                // A developer never manages releases, whatever the token holds.
                "abilities": ["read", "build", "release_operate"],
                "asks_first_for": ["release_operate"],
                "only_apps": ["Kite"],
                "expires_at": 4_102_444_800_i64,
            },
        })
    );
    let person = call(&d, &d.dev, "whoami", json!({})).await;
    assert!(person["structuredContent"].get("token").is_none());

    // An app the owner left is named by its ID alone, never left out: an
    // empty list would read as every app.
    sqlx::query("DELETE FROM project_members WHERE id = 'm1'")
        .execute(&d.pool)
        .await
        .unwrap();
    let me = call(&d, made["token"].as_str().unwrap(), "whoami", json!({})).await;
    assert_eq!(me["structuredContent"]["token"]["only_apps"], json!(["p1"]));

    // From before abilities: over MCP it reads and builds, no more.
    sqlx::query(
        "UPDATE api_tokens SET abilities = NULL, approval_abilities = NULL WHERE name = 'agent'",
    )
    .execute(&d.pool)
    .await
    .unwrap();
    let me = call(&d, made["token"].as_str().unwrap(), "whoami", json!({})).await;
    let abilities = &me["structuredContent"]["token"]["abilities"];
    assert_eq!(*abilities, json!(["read", "build"]));
}

#[tokio::test]
async fn a_refused_call_keeps_what_the_api_said() {
    let d = daemon().await;
    enable(&d.pool).await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = 'dev'")
        .execute(&d.pool)
        .await
        .unwrap();
    let managing = token_with_role(&d, &d.dev, "admin", json!(["manage"])).await;
    let wrong = json!({"operation": "create_project", "body": {"name": 5}});
    let refused = failure(&call(&d, &managing, "change_data", wrong).await);
    assert_eq!(refused["retryable"], false, "{refused}");
    let error = refused["error"].as_str().unwrap();
    assert!(error.contains("\nname: "), "{error}");

    // The API stops what the tool list lets through: this token may use
    // change_data, but not for releases.
    let freeze = json!({
        "operation": "set_release_freeze",
        "body": {"project_id": "p1", "reason": "Sale"},
    });
    let refused = failure(&call(&d, &managing, "change_data", freeze).await);
    assert_eq!(refused["status"], 403, "{refused}");
    assert_eq!(refused["needs_ability"], "release_manage", "{refused}");
}

#[tokio::test]
async fn build_tools_go_through_the_api_checks() {
    let d = daemon().await;
    enable(&d.pool).await;

    // A finished build answers at once.
    let waited = call(&d, &d.dev, "wait_for_build", json!({"build_id": "b1"})).await;
    assert_eq!(waited["structuredContent"]["done"], true);
    assert_eq!(waited["structuredContent"]["status"], "failed");

    // A QA viewer is not offered build tools, and calling one anyway fails.
    let body = rpc(
        "tools/call",
        json!({"name": "cancel_build", "arguments": {"build_id": "b1"}}),
    );
    let reply = ask(&d, &d.qa, &body).await;
    let refused = failure(&reply["result"]);
    assert_eq!(refused["code"], "insufficient_role", "{refused}");
    // No token would help, so it does not send the agent for one.
    assert!(refused.get("needs_ability").is_none(), "{refused}");
    let status: String = sqlx::query_scalar("SELECT status FROM builds WHERE id = 'b3'")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(status, "running");
}

#[tokio::test]
async fn a_call_that_waits_for_a_person_says_so() {
    let d = daemon().await;
    enable(&d.pool).await;
    let created: Value = reqwest::Client::new()
        .post(format!("{}/v1/api-tokens", d.base))
        .bearer_auth(&d.dev)
        .json(&json!({"name": "agent", "role": "developer", "abilities": ["build"], "approval_abilities": ["build"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = created["token"].as_str().unwrap();

    let waiting = call(&d, token, "cancel_build", json!({"build_id": "b3"})).await;
    assert_ne!(waiting["isError"], true, "{waiting}");
    let text = waiting["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with(
            "Waiting for a person to approve. Nothing was done yet. Approval request "
        ),
        "{text}"
    );
    assert_eq!(waiting["structuredContent"]["waiting_for_approval"], true);
    assert!(
        text.ends_with("Ask again with get_approval_request."),
        "{text}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM builds WHERE id = 'b3'")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(status, "running");

    let id: String = sqlx::query_scalar("SELECT id FROM approval_requests")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    let read = call(
        &d,
        token,
        "get_approval_request",
        json!({"approval_request_id": id}),
    )
    .await;
    assert_eq!(read["structuredContent"]["status"], "pending", "{read}");
    assert_eq!(read["structuredContent"]["summary"], "Cancel a build");
}

/// Makes an API token as `session` with the given abilities.
async fn token_with(d: &Daemon, session: &str, abilities: Value) -> String {
    token_with_role(d, session, "developer", abilities).await
}

async fn token_with_role(d: &Daemon, session: &str, role: &str, abilities: Value) -> String {
    let response = reqwest::Client::new()
        .post(format!("{}/v1/api-tokens", d.base))
        .bearer_auth(session)
        .json(&json!({"name": "agent", "role": role, "abilities": abilities}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    body["token"].as_str().unwrap().to_string()
}

const OPERATE_TOOLS: [&str; 3] = ["pause_release", "halt_release", "retry_release"];
const MANAGE_TOOLS: [&str; 6] = [
    "resume_release",
    "update_rollout",
    "complete_release",
    "approve_release",
    "release_now",
    "promote_build",
];

#[tokio::test]
async fn release_tools_need_a_token_with_the_ability() {
    let d = daemon().await;
    enable(&d.pool).await;
    let body = rpc("tools/list", json!({}));
    let names = |token: String| {
        let d = &d;
        let body = &body;
        async move { tool_names(&ask(d, &token, body).await) }
    };

    // A sign-in session never sees them, though it may act in the web app.
    let session = names(d.dev.clone()).await;
    for tool in OPERATE_TOOLS.iter().chain(MANAGE_TOOLS.iter()) {
        assert!(
            !session.contains(&tool.to_string()),
            "{tool} in {session:?}"
        );
    }

    // Nor does a token made before abilities existed, whatever its role implies.
    let legacy = crate::token::generate_token();
    sqlx::query(
        "INSERT INTO api_tokens (id, name, token_hash, prefix, created_by, role, created_at) \
         VALUES ('old', 'old', ?1, ?2, 'dev', 'developer', 0)",
    )
    .bind(crate::token::hash_token(&legacy))
    .bind(&legacy[..8])
    .execute(&d.pool)
    .await
    .unwrap();
    let old = names(legacy).await;
    assert!(old.contains(&"run_build".to_string()), "{old:?}");
    assert!(!old.contains(&"pause_release".to_string()), "{old:?}");

    // release_operate shows pause, halt and retry only, marked destructive.
    let operator = token_with(&d, &d.dev, json!(["build", "release_operate"])).await;
    let listed = ask(&d, &operator, &body).await;
    let operate = tool_names(&listed);
    for tool in OPERATE_TOOLS {
        assert!(operate.contains(&tool.to_string()), "{tool} missing");
        let described = listed_tool(&listed, tool);
        assert_eq!(described["annotations"]["destructiveHint"], true);
        assert_eq!(described["annotations"]["readOnlyHint"], false);
    }
    for tool in MANAGE_TOOLS {
        assert!(!operate.contains(&tool.to_string()), "{tool} listed");
    }
    // A tool that is not listed cannot be called either, and says why.
    let release = json!({"release_id": "r1"});
    let builder = token_with(&d, &d.dev, json!(["build"])).await;
    let refused = failure(&call(&d, &builder, "pause_release", release.clone()).await);
    assert_eq!(refused["code"], "tool_not_allowed", "{refused}");
    assert_eq!(refused["needs_ability"], "release_operate");
    // No ability helps a developer to resume one.
    let refused = failure(&call(&d, &operator, "resume_release", release).await);
    assert_eq!(refused["code"], "insufficient_role", "{refused}");
    // One that does not exist stays a protocol error.
    let unknown = rpc(
        "tools/call",
        json!({"name": "no_such_tool", "arguments": {}}),
    );
    let unknown = ask(&d, &operator, &unknown).await;
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");

    // A read-only token sees no build or release tools.
    let reader = token_with(&d, &d.dev, json!(["read"])).await;
    let read = names(reader).await;
    assert!(!read.contains(&"run_build".to_string()), "{read:?}");
    assert!(!read.contains(&"pause_release".to_string()), "{read:?}");

    // release_manage shows the rest.
    let manager = token_with(&d, &d.dev, json!(["release_manage"])).await;
    let manage = names(manager).await;
    for tool in MANAGE_TOOLS {
        assert!(manage.contains(&tool.to_string()), "{tool} missing");
    }

    // The API still checks every call: another person's app is out of reach.
    sqlx::query(
        "INSERT INTO releases (id, project_id, build_id, artifact_id, store, track, state, \
         rollout_fraction, created_at, updated_at) \
         VALUES ('r2', 'p2', 'b2', NULL, 'google_play', 'production', 'rolling', 0.2, 0, 0)",
    )
    .execute(&d.pool)
    .await
    .unwrap();
    let result = call(&d, &operator, "pause_release", json!({"release_id": "r2"})).await;
    assert_eq!(result["isError"], true, "{result}");
    let state: String = sqlx::query_scalar("SELECT state FROM releases WHERE id = 'r2'")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    assert_eq!(state, "rolling");

    // A percentage outside 0 to 100 is refused before the API is called.
    let result = call(
        &d,
        &token_with(&d, &d.dev, json!(["release_manage"])).await,
        "update_rollout",
        json!({"release_id": "r2", "percent": 150}),
    )
    .await;
    assert_eq!(result["isError"], true, "{result}");
}

#[test]
fn an_approval_request_is_reported_as_waiting() {
    // The API's 202 body is an ApprovalRequest.
    let pending = json!({
        "id": "apr_1", "status": "pending", "ability": "release_manage",
        "method": "POST", "path": "/v1/releases/r1/complete",
        "summary": "Complete a release", "token_id": "t1", "token_name": "agent",
        "requested_by_email": "dev@example.com", "created_at": 0, "expires_at": 86400,
        "url": "https://oore.example/approvals/apr_1", "can_decide": false,
    });
    let reported = super::answer::waiting_for_approval_for_tests(202, &pending).unwrap();
    assert_eq!(reported["waiting_for_approval"], true);
    assert_eq!(reported["approval_request"]["id"], "apr_1");
    assert_eq!(
        reported["approval_request"]["url"],
        "https://oore.example/approvals/apr_1"
    );
    // Who asked is not repeated to the agent.
    assert!(reported["approval_request"].get("token_id").is_none());
    let next = reported["next"].as_str().unwrap();
    assert!(next.contains("apr_1"), "{next}");
    assert!(next.contains("get_approval_request"), "{next}");
    // An accepted release action is an ordinary answer, not a wait.
    let release = json!({"id": "r1", "state": "paused", "status": "pending"});
    assert!(super::answer::waiting_for_approval_for_tests(202, &release).is_none());
    // Only a 202 is a wait.
    assert!(super::answer::waiting_for_approval_for_tests(200, &pending).is_none());
}

#[tokio::test]
async fn other_data_is_found_and_read_as_the_caller() {
    let d = daemon().await;
    enable(&d.pool).await;
    let found = call(&d, &d.dev, "find", json!({"question": "app members"})).await;
    let first = &found["structuredContent"]["found"][0];
    assert_eq!(first["operation"], "list_project_members");
    assert_eq!(first["use"], "read_data");
    assert_eq!(first["takes"][0], "project_id");

    let read = |token: String, arguments: Value| {
        let d = &d;
        async move { call(d, &token, "read_data", arguments).await }
    };
    let members = json!({"operation": "list_project_members", "parameters": {"project_id": "p1"}});
    let answer = read(d.dev.clone(), members.clone()).await;
    assert_eq!(
        answer["structuredContent"]["data"]["members"][1]["user_id"],
        "qa"
    );
    let part = json!({"operation": "list_project_members", "parameters": {"project_id": "p1"}, "path": "members.0.user_id"});
    let answer = read(d.dev.clone(), part).await;
    assert_eq!(answer["structuredContent"]["data"], "dev");

    // The API's own checks still decide.
    let refused = read(d.outsider.clone(), members).await;
    assert_eq!(refused["isError"], true);

    for (arguments, expected) in [
        (
            json!({"operation": "list_project_members"}),
            "project_id is required",
        ),
        (
            json!({"operation": "list_project_members", "parameters": {"project_id": "p1", "nope": 1}}),
            "There is no argument nope",
        ),
        (json!({"operation": "list_builds"}), "Call list_builds"),
        (
            json!({"operation": "list_latest_install_links"}),
            "links anyone can install from",
        ),
        (
            json!({"operation": "create_api_token"}),
            "decides who may do what",
        ),
        (json!({"operation": "create_project"}), "Call change_data"),
    ] {
        let refused = read(d.dev.clone(), arguments).await;
        let text = refused["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(expected), "{text}");
        assert_eq!(refused["isError"], true);
    }
}

#[tokio::test]
async fn admin_data_needs_its_own_ability() {
    let d = daemon().await;
    enable(&d.pool).await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = 'dev'")
        .execute(&d.pool)
        .await
        .unwrap();
    let users = json!({"operation": "list_users"});
    // A sign-in session and a token without the ability are refused, even
    // though the person is an admin.
    let reading = token_with_role(&d, &d.dev, "admin", json!(["read"])).await;
    for token in [&d.dev, &reading] {
        let refused = call(&d, token, "read_data", users.clone()).await;
        let text = refused["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("admin_read_not_allowed"), "{text}");
        assert!(text.contains("read_admin"));
    }
    let admin = token_with_role(&d, &d.dev, "admin", json!(["read", "read_admin"])).await;
    let answer = call(&d, &admin, "read_data", users.clone()).await;
    assert!(
        answer["structuredContent"]["data"]["users"].is_array(),
        "{answer}"
    );

    // The role still limits: a developer's token cannot list users.
    sqlx::query("UPDATE users SET role = 'developer' WHERE id = 'dev'")
        .execute(&d.pool)
        .await
        .unwrap();
    let refused = call(&d, &admin, "read_data", users.clone()).await;
    assert_eq!(refused["isError"], true);
    // And no ability opens it for a tester.
    let refused = failure(&call(&d, &d.qa, "read_data", users).await);
    assert_eq!(refused["code"], "insufficient_role", "{refused}");
}

#[tokio::test]
async fn changes_need_a_managing_token_and_a_labelled_operation() {
    let d = daemon().await;
    enable(&d.pool).await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = 'dev'")
        .execute(&d.pool)
        .await
        .unwrap();
    let app: String = sqlx::query_scalar("SELECT name FROM projects WHERE id = 'p1'")
        .fetch_one(&d.pool)
        .await
        .unwrap();
    let rename = json!({
        "operation": "update_project",
        "parameters": {"project_id": app},
        "body": {"description": "Funds"},
    });

    // Neither a session nor a token that only builds is offered it.
    let building = token_with_role(&d, &d.dev, "admin", json!(["read", "build"])).await;
    for token in [&d.dev, &building] {
        let body = rpc(
            "tools/call",
            json!({"name": "change_data", "arguments": rename}),
        );
        let reply = ask(&d, token, &body).await;
        assert_eq!(failure(&reply["result"])["needs_ability"], "manage");
    }
    let freeze = json!({"operation": "set_release_freeze", "body": {"reason": "Sale"}});
    let refused = failure(&call(&d, &building, "change_data", freeze).await);
    assert_eq!(refused["needs_ability"], "release_manage", "{refused}");

    let managing = token_with_role(&d, &d.dev, "admin", json!(["read", "manage"])).await;
    let description = || async {
        sqlx::query_scalar::<_, Option<String>>("SELECT description FROM projects WHERE id = 'p1'")
            .fetch_one(&d.pool)
            .await
            .unwrap()
    };
    let mut dry = rename.clone();
    dry["dry_run"] = json!(true);
    let answer = call(&d, &managing, "change_data", dry).await;
    assert_eq!(
        answer["structuredContent"]["request"]["path"],
        "/v1/projects/p1"
    );
    assert_ne!(description().await.as_deref(), Some("Funds"));

    let answer = call(&d, &managing, "change_data", rename).await;
    assert_eq!(answer["isError"], false, "{answer}");
    assert_eq!(description().await.as_deref(), Some("Funds"));

    for (arguments, expected) in [
        (
            json!({"operation": "update_project", "parameters": {"project_id": "p1"}, "body": {"nme": "x"}}),
            "no field nme",
        ),
        (json!({"operation": "create_project"}), "needs name"),
        (
            json!({"operation": "create_project", "parameters": {"name": "x"}}),
            "name goes in body",
        ),
        // A key it would drop would make a retry look safe.
        (
            json!({"operation": "create_project", "body": {"name": "x"}, "idempotency_key": "k"}),
            "takes no idempotency_key",
        ),
        (
            json!({"operation": "delete_project", "parameters": {"project_id": "p1"}}),
            "it deletes for good",
        ),
        (
            json!({"operation": "create_project_secret"}),
            "do not go through an agent",
        ),
        (json!({"operation": "get_project"}), "Call read_data"),
        (json!({"operation": "cancel_build"}), "Call cancel_build"),
    ] {
        let refused = call(&d, &managing, "change_data", arguments).await;
        let text = refused["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(expected), "{text}");
    }
}

#[tokio::test]
async fn a_freeze_of_every_app_needs_a_token_that_manages_releases_everywhere() {
    let d = daemon().await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = 'dev'")
        .execute(&d.pool)
        .await
        .unwrap();
    let client = reqwest::Client::new();
    let url = format!("{}/v1/release-freezes", d.base);
    let set = async |token: &str| {
        let body = json!({"reason": "Holiday"});
        let request = client.put(&url).bearer_auth(token).json(&body);
        request.send().await.unwrap()
    };
    let token = async |limits: Value| -> String {
        let mut body = json!({"name": "agent", "role": "admin"});
        for (key, value) in limits.as_object().unwrap() {
            body[key] = value.clone();
        }
        let request = client.post(format!("{}/v1/api-tokens", d.base));
        let made = request
            .bearer_auth(&d.dev)
            .json(&body)
            .send()
            .await
            .unwrap();
        let made: Value = made.json().await.unwrap();
        made["token"].as_str().unwrap().to_string()
    };
    let reader = token(json!({"abilities": ["read"]})).await;
    let one_app = token(json!({"abilities": ["release_manage"], "project_ids": ["p1"]})).await;
    let gated = json!({"abilities": ["release_manage"], "approval_abilities": ["release_manage"]});
    let gated = token(gated).await;
    let manager = token(json!({"abilities": ["release_manage"]})).await;

    assert_eq!(set(&reader).await.status(), 403);
    assert_eq!(set(&one_app).await.status(), 403);
    assert_eq!(set(&gated).await.status(), 202);
    let count = "SELECT COUNT(*) FROM release_freezes";
    let count: i64 = sqlx::query_scalar(count).fetch_one(&d.pool).await.unwrap();
    assert_eq!(count, 0);

    let made: Value = set(&manager).await.json().await.unwrap();
    let one = format!("{url}/{}", made["id"].as_str().unwrap());
    for (who, status) in [
        (&reader, 403),
        (&one_app, 403),
        (&gated, 202),
        (&manager, 204),
    ] {
        let lifted = client.delete(&one).bearer_auth(who).send().await.unwrap();
        assert_eq!(lifted.status(), status);
    }
    // A person's own session is not limited by any of it.
    assert_eq!(set(&d.dev).await.status(), 200);
}
