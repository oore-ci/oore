use serde_json::{Value, json};

use crate::store::test_db::TestDaemon;
use crate::token::hash_token;

/// A daemon with local file storage and two apps, `p1` with the pipelines
/// `pl1` and `pl2` and `p2` with `pl3`. The runner `mac` runs build `b1` of
/// `p1`, and `mini` runs `b2` of `p2`. A runner's token is its name, and the
/// signing grant of a build is `grant-` and its id. `lead` maintains `p1`,
/// `dev` develops it and `other` maintains `p2`.
pub(crate) struct World {
    daemon: TestDaemon,
    pub(crate) owner: String,
    files: tempfile::TempDir,
}

impl std::ops::Deref for World {
    type Target = TestDaemon;
    fn deref(&self) -> &Self::Target {
        &self.daemon
    }
}

pub(crate) async fn world() -> World {
    let daemon = TestDaemon::start_with_setup(
        &[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             SELECT value, value || '@example.com', value, \
                CASE value WHEN 'owner' THEN 'owner' ELSE 'developer' END, 0, 0 \
             FROM json_each('[\"owner\",\"lead\",\"dev\",\"other\"]')",
            "INSERT INTO integrations (id, provider, auth_mode, created_by, created_at, updated_at) \
             VALUES ('i1', 'local_git', 'local_path', 'owner', 0, 0)",
            "INSERT INTO integration_installations (id, integration_id, external_id, account_name, created_at, updated_at) \
             VALUES ('inst1', 'i1', '1', 'acme', 0, 0)",
            "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, html_url, created_at, updated_at) \
             VALUES ('repo1', 'inst1', '1', 'acme/app', 'file:///oore-no-such-repository', 0, 0)",
            "INSERT INTO projects (id, name, created_by, repository_id, created_at, updated_at) \
             VALUES ('p1', 'Kite', 'owner', 'repo1', 0, 0), ('p2', 'Coin', 'owner', 'repo1', 0, 0)",
            "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
             VALUES ('m1', 'p1', 'lead', 'maintainer', 'owner', 0, 0), \
                    ('m2', 'p1', 'dev', 'developer', 'owner', 0, 0), \
                    ('m3', 'p2', 'other', 'maintainer', 'owner', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'Android', 0, 0), ('pl2', 'p1', 'Beta', 0, 0), \
                    ('pl3', 'p2', 'Android', 0, 0)",
        ],
        Some(None),
    )
    .await;
    let owner = daemon.session("owner").await;
    let world = World {
        daemon,
        owner,
        files: tempfile::tempdir().unwrap(),
    };
    world.store_files(true).await;
    for (build, pipeline, runner) in [("b1", "pl1", "mac"), ("b2", "pl3", "mini")] {
        sqlx::query(
            "INSERT INTO runners (id, name, token_hash, status, registered_by, created_at, updated_at) \
             VALUES (?1, ?1, ?2, 'online', 'owner', 0, 0)",
        )
        .bind(runner)
        .bind(hash_token(runner))
        .execute(&world.pool)
        .await
        .unwrap();
        world.start_build(build, pipeline, runner).await;
    }
    world
}

impl World {
    /// Turns file storage on or off, as in Settings.
    pub(crate) async fn store_files(&self, on: bool) {
        let settings = if on {
            json!({ "provider": "local", "local_base_dir": self.files.path() })
        } else {
            json!({ "provider": "disabled" })
        };
        let path = "/v1/settings/artifact-storage";
        let (status, answer) = self.send("PUT", &self.owner, path, settings).await;
        assert_eq!(status, 200, "{answer}");
    }

    pub(crate) async fn send(
        &self,
        method: &str,
        token: &str,
        path: &str,
        body: Value,
    ) -> (u16, Value) {
        self.request(method, Some(token), path, Some(body)).await
    }

    pub(crate) async fn exec(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(&self.pool).await.unwrap();
    }

    pub(crate) async fn texts(&self, sql: &'static str) -> Vec<String> {
        sqlx::query_scalar(sql).fetch_all(&self.pool).await.unwrap()
    }

    /// A build that `runner` has under way.
    pub(crate) async fn start_build(&self, id: &str, pipeline: &str, runner: &str) {
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, trigger_type, \
                config_snapshot, queued_at, created_at, updated_at, status, runner_id, signing_token_hash) \
             VALUES (?1, (SELECT project_id FROM pipelines WHERE id = ?2), ?2, \
                (SELECT COUNT(*) + 1 FROM builds), 'manual', '{\"repository_id\":\"repo1\"}', \
                0, 0, 0, 'running', ?3, ?4)",
        )
        .bind(id)
        .bind(pipeline)
        .bind(runner)
        .bind(hash_token(&format!("grant-{id}")))
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// Ends a build as its runner does.
    pub(crate) async fn finish_build(&self, runner: &str, build: &str, state: &str) {
        let path = format!("/v1/runners/{runner}/jobs/{build}/status");
        let (status, answer) = self
            .send("POST", runner, &path, json!({ "status": state }))
            .await;
        assert_eq!(status, 200, "{answer}");
    }

    async fn reserve(&self, runner: &str, build: &str, file: Value) -> (u16, Value) {
        let path = format!("/v1/runners/{runner}/jobs/{build}/artifacts");
        self.send("POST", runner, &path, file).await
    }

    /// Reserves an upload and returns the file's id and where to send it.
    async fn reserved(&self, runner: &str, build: &str, name: &str) -> (String, String) {
        let file = json!({ "name": name, "artifact_type": "apk" });
        let (status, answer) = self.reserve(runner, build, file).await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["artifact"]["state"], "pending");
        let address = answer["upload_url"].as_str().unwrap();
        let path = address.find("/v1/").expect("a path of this daemon");
        let id = answer["artifact"]["id"].as_str().unwrap();
        (id.to_string(), address[path..].to_string())
    }

    async fn upload(&self, address: &str, bytes: &'static str) -> u16 {
        let request = self.client.put(format!("{}{address}", self.base));
        request.body(bytes).send().await.unwrap().status().as_u16()
    }

    /// Ends an upload with `complete` or `abort`.
    async fn end_upload(&self, runner: &str, build: &str, file: &str, how: &str) -> (u16, Value) {
        let path = format!("/v1/runners/{runner}/jobs/{build}/artifacts/{file}/{how}");
        self.send("POST", runner, &path, json!({})).await
    }

    /// Uploads a file the way a runner does, and returns its id.
    pub(crate) async fn add_file(
        &self,
        runner: &str,
        build: &str,
        name: &str,
        bytes: &'static str,
    ) -> String {
        let (file, address) = self.reserved(runner, build, name).await;
        assert_eq!(self.upload(&address, bytes).await, 200);
        let (status, answer) = self.end_upload(runner, build, &file, "complete").await;
        assert_eq!(status, 200, "{answer}");
        file
    }

    async fn download_link(&self, token: &str, file: &str) -> (u16, Value) {
        let path = format!("/v1/artifacts/{file}/download-link");
        self.request("POST", Some(token), &path, None).await
    }

    /// What someone who downloads the file gets.
    async fn downloaded(&self, file: &str) -> String {
        let (status, answer) = self.download_link(&self.owner, file).await;
        assert_eq!(status, 200, "{answer}");
        let link = answer["download_url"].as_str().unwrap();
        let response = self.client.get(format!("{}{link}", self.base)).send().await;
        let response = response.unwrap();
        assert_eq!(response.status(), 200);
        response.text().await.unwrap()
    }

    /// The names of the files in storage.
    pub(crate) fn stored(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut folders = vec![self.files.path().to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    folders.push(entry.path());
                } else {
                    names.push(entry.file_name().into_string().unwrap());
                }
            }
        }
        names.sort();
        names
    }
}

/// The ids in a list of files.
fn ids(answer: &(u16, Value)) -> Vec<&str> {
    assert_eq!(answer.0, 200, "{}", answer.1);
    let files = answer.1["artifacts"].as_array().unwrap();
    files.iter().map(|f| f["id"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_file_is_offered_only_once_its_upload_is_complete() {
    let w = world().await;
    let (file, address) = w.reserved("mac", "b1", "app.apk").await;
    let lists = async || {
        let query = json!({ "build_ids": ["b1"] });
        [
            w.get(&w.owner, "/v1/builds/b1/artifacts").await,
            w.get(&w.owner, "/v1/projects/p1/artifacts").await,
            w.send("POST", &w.owner, "/v1/artifacts/query", query).await,
        ]
    };

    for uploaded in [false, true] {
        if uploaded {
            assert_eq!(w.upload(&address, "the app").await, 200);
        }
        for list in &lists().await {
            assert!(ids(list).is_empty(), "uploaded: {uploaded}");
        }
        assert_eq!(w.download_link(&w.owner, &file).await.0, 404);
    }

    assert_eq!(w.end_upload("mac", "b1", &file, "complete").await.0, 200);
    for list in &lists().await {
        assert_eq!(ids(list), [&file]);
    }
    assert_eq!(w.downloaded(&file).await, "the app");
}

#[tokio::test]
async fn an_upload_address_works_once_so_a_finished_file_cannot_be_replaced() {
    let w = world().await;
    let (file, address) = w.reserved("mac", "b1", "app.apk").await;
    assert_eq!(w.upload(&address, "the app").await, 200);
    assert_eq!(w.end_upload("mac", "b1", &file, "complete").await.0, 200);

    assert_eq!(w.upload(&address, "another app").await, 401);
    assert_eq!(w.downloaded(&file).await, "the app");
    assert_eq!(w.stored(), ["app.apk"]);
}

#[tokio::test]
async fn a_finished_file_stays_when_its_upload_is_ended_again() {
    let w = world().await;
    let file = w.add_file("mac", "b1", "app.apk", "the app").await;

    for how in ["complete", "abort"] {
        let (status, refused) = w.end_upload("mac", "b1", &file, how).await;
        assert_eq!(
            (status, &refused["code"]),
            (409, &json!("artifact_not_pending"))
        );
        let listed = w.get(&w.owner, "/v1/builds/b1/artifacts").await;
        assert_eq!(ids(&listed), [&file], "after {how}");
        assert_eq!(w.downloaded(&file).await, "the app");
    }
}

#[tokio::test]
async fn a_runner_cannot_add_or_end_uploads_of_a_build_it_does_not_hold() {
    let w = world().await;
    let (file, _) = w.reserved("mac", "b1", "app.apk").await;
    let apk = json!({ "name": "planted.apk", "artifact_type": "apk" });

    let (status, refused) = w.reserve("mini", "b1", apk.clone()).await;
    assert_eq!((status, &refused["code"]), (403, &json!("runner_mismatch")));
    let in_its_name = "/v1/runners/mac/jobs/b1/artifacts";
    assert_eq!(w.send("POST", "mini", in_its_name, apk).await.0, 403);
    for how in ["complete", "abort"] {
        // As a file of that build, and as one of its own.
        for build in ["b1", "b2"] {
            let (status, answer) = w.end_upload("mini", build, &file, how).await;
            assert_eq!(status, 409, "{how} in {build}: {answer}");
        }
        let in_its_name = format!("{in_its_name}/{file}/{how}");
        assert_eq!(w.send("POST", "mini", &in_its_name, json!({})).await.0, 403);
    }

    let rows = w.texts("SELECT name || ' ' || state FROM artifacts").await;
    assert_eq!(rows, ["app.apk pending"]);
}

#[tokio::test]
async fn a_file_a_build_already_has_is_not_uploaded_again() {
    let w = world().await;
    let checksum = hash_token("the app");
    let same = json!({ "name": "app.apk", "artifact_type": "apk", "checksum": checksum });
    let reserve = async |runner: &str, build: &str| {
        let (status, answer) = w.reserve(runner, build, same.clone()).await;
        assert_eq!(status, 200, "{answer}");
        let id = answer["artifact"]["id"].as_str().unwrap().to_string();
        (id, answer["upload_url"].as_str().unwrap().to_string())
    };

    let (lost, _) = reserve("mac", "b1").await;
    // Its upload never finished, so there is nothing to reuse.
    let (file, address) = reserve("mac", "b1").await;
    assert_ne!(file, lost);
    let path = address.find("/v1/").unwrap();
    assert_eq!(w.upload(&address[path..], "the app").await, 200);
    assert_eq!(w.end_upload("mac", "b1", &file, "complete").await.0, 200);

    assert_eq!(reserve("mac", "b1").await, (file.clone(), String::new()));
    // The same file in a build of another app is a file of its own.
    let (theirs, address) = reserve("mini", "b2").await;
    assert_ne!(theirs, file);
    assert!(!address.is_empty());
}

#[tokio::test]
async fn an_upload_that_ends_after_oore_gave_up_on_it_leaves_no_file() {
    let w = world().await;
    let (file, address) = w.reserved("mac", "b1", "app.apk").await;
    // The sweep comes by while the last bytes are on their way.
    w.exec("UPDATE artifacts SET state = 'failed', error_message = 'upload reservation expired'")
        .await;
    assert_eq!(w.upload(&address, "the app").await, 401);
    assert!(w.stored().is_empty());

    assert_eq!(w.end_upload("mac", "b1", &file, "complete").await.0, 409);

    let listed = w.get(&w.owner, "/v1/builds/b1/artifacts").await;
    assert!(ids(&listed).is_empty());
}

#[tokio::test]
async fn a_file_that_is_not_the_announced_one_is_not_offered() {
    let w = world().await;
    let sha256 = hash_token("the app");
    for (size, checksum, sent) in [
        (Some(7), Some(&sha256), None),
        (None, None, None),
        (Some(8), None, Some("the app")),
        (Some(7), Some(&sha256), Some("not app")),
    ] {
        let file = json!({
            "name": "app.apk", "artifact_type": "apk", "file_size": size, "checksum": checksum,
        });
        let (_, answer) = w.reserve("mac", "b1", file).await;
        let id = answer["artifact"]["id"].as_str().unwrap();
        let address = answer["upload_url"].as_str().unwrap();
        if let Some(sent) = sent {
            let path = &address[address.find("/v1/").unwrap()..];
            assert_eq!(w.upload(path, sent).await, 200);
        }
        let (status, refused) = w.end_upload("mac", "b1", id, "complete").await;
        assert_eq!(
            (status, &refused["code"]),
            (409, &json!("artifact_upload_mismatch")),
            "{size:?} {checksum:?} {sent:?}: {refused}"
        );
        assert!(w.stored().is_empty(), "{sent:?}");
        // As the runner does after any failure.
        assert_eq!(w.end_upload("mac", "b1", id, "abort").await.0, 409);
    }
    let listed = w.get(&w.owner, "/v1/builds/b1/artifacts").await;
    assert!(ids(&listed).is_empty());

    // The same file, sent whole, is taken; the case of the checksum is free.
    let file = json!({
        "name": "app.apk", "artifact_type": "apk", "file_size": 7,
        "checksum": sha256.to_uppercase(),
    });
    let (_, answer) = w.reserve("mac", "b1", file).await;
    let id = answer["artifact"]["id"].as_str().unwrap();
    let address = answer["upload_url"].as_str().unwrap();
    let path = &address[address.find("/v1/").unwrap()..];
    assert_eq!(w.upload(path, "the app").await, 200);
    assert_eq!(w.end_upload("mac", "b1", id, "complete").await.0, 200);
    assert_eq!(w.downloaded(id).await, "the app");
}

#[tokio::test]
async fn an_upload_given_up_leaves_no_file() {
    let w = world().await;
    let (file, address) = w.reserved("mac", "b1", "app.apk").await;
    assert_eq!(w.upload(&address, "the app").await, 200);
    // Another runner cannot take it away.
    assert_eq!(w.end_upload("mini", "b1", &file, "abort").await.0, 409);
    assert_eq!(w.stored(), ["app.apk"]);
    assert_eq!(w.end_upload("mac", "b1", &file, "abort").await.0, 200);
    assert!(w.stored().is_empty());

    // Given up first, while the bytes were on their way.
    let (file, address) = w.reserved("mac", "b1", "app.apk").await;
    assert_eq!(w.end_upload("mac", "b1", &file, "abort").await.0, 200);
    assert_eq!(w.upload(&address, "the app").await, 401);
    assert!(w.stored().is_empty());
}

#[tokio::test]
async fn a_file_name_cannot_lead_out_of_its_builds_folder() {
    let w = world().await;
    let long = "x".repeat(256);
    for name in [
        "../../app.apk",
        "/etc/app.apk",
        "..\\app.apk",
        "  ",
        ".",
        "..",
        "a\0b",
        &long,
    ] {
        let file = json!({ "name": name, "artifact_type": "apk" });
        let (status, refused) = w.reserve("mac", "b1", file).await;
        assert_eq!(status, 400, "{name}: {refused}");
        assert_eq!(refused["code"], "invalid_name", "{name}");
    }
    assert!(w.texts("SELECT id FROM artifacts").await.is_empty());

    let longest: &'static str = "x".repeat(255).leak();
    for name in ["..apk", longest] {
        let file = w.add_file("mac", "b1", name, "the app").await;
        assert_eq!(w.downloaded(&file).await, "the app", "{name}");
    }
}

#[tokio::test]
async fn people_and_tokens_see_only_the_files_of_their_own_apps() {
    let w = world().await;
    let ours = &w.add_file("mac", "b1", "kite.apk", "kite").await;
    let theirs = &w.add_file("mini", "b2", "coin.apk", "coin").await;
    let limited = json!({ "name": "kite", "role": "admin", "project_ids": ["p1"] });
    let (status, made) = w.send("POST", &w.owner, "/v1/api-tokens", limited).await;
    assert_eq!(status, 200, "{made}");
    let lead = w.session("lead").await;

    for token in [lead.as_str(), made["token"].as_str().unwrap()] {
        for (path, seen) in [
            ("/v1/builds/b1/artifacts", true),
            ("/v1/projects/p1/artifacts", true),
            ("/v1/builds/b2/artifacts", false),
            ("/v1/projects/p2/artifacts", false),
        ] {
            let answer = w.get(token, path).await;
            if seen {
                assert_eq!(ids(&answer), [ours], "{path}");
            } else {
                assert_eq!(answer.0, 404, "{path}: {}", answer.1);
            }
        }
        let both = json!({ "build_ids": ["b1", "b2"] });
        let found = w.send("POST", token, "/v1/artifacts/query", both).await;
        assert_eq!(ids(&found), [ours]);
        let (status, answer) = w.download_link(token, theirs).await;
        assert_eq!(status, 404, "{answer}");
    }
    assert_eq!(w.download_link(&lead, ours).await.0, 200);
}

#[tokio::test]
async fn a_file_lives_as_long_as_its_apps_own_limit_says() {
    const DAY: i64 = 86_400;
    let w = world().await;
    w.exec(
        "INSERT INTO retention_policy (id, enabled, artifact_ttl_days, cleanup_target, created_at, updated_at) \
         VALUES (1, 1, 30, 'artifacts_only', 0, 0)",
    )
    .await;
    let own = json!({ "artifact_ttl_days": 7 });
    let path = "/v1/projects/p1/retention";
    let (status, answer) = w.send("PUT", &w.owner, path, own).await;
    assert_eq!(status, 200, "{answer}");
    let file = w.add_file("mac", "b1", "kite.apk", "kite").await;
    w.add_file("mini", "b2", "coin.apk", "coin").await;

    let lives: Vec<i64> =
        sqlx::query_scalar("SELECT expires_at - created_at FROM artifacts ORDER BY build_id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(lives, [7 * DAY, 30 * DAY]);

    // Its time is up, and the cleanup has not come by yet.
    w.exec("UPDATE artifacts SET expires_at = 1 WHERE build_id = 'b1'")
        .await;
    let (status, answer) = w.download_link(&w.owner, &file).await;
    assert_eq!((status, &answer["code"]), (410, &json!("artifact_expired")));
}
