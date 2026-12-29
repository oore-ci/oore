//! Oore's public HTTP API, as the web app and the CLI call it. A test drives
//! the daemon through this and nothing else.
//!
//! The helpers panic with the daemon's answer when a call that should work
//! is refused: in a test that is the useful failure. [`Api::send`] returns
//! the status instead, for a test that expects a refusal.

use std::path::Path;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::wait_for;

/// The statuses a build ends in.
const FINAL_BUILD_STATUSES: [&str; 5] = ["succeeded", "failed", "canceled", "timed_out", "expired"];
/// The most log lines the daemon returns for one request.
const LOG_PAGE: usize = 1000;

/// A client of one daemon, signed in or not.
#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

/// An app, which the API calls a project.
#[derive(Debug, Clone)]
pub struct App {
    pub id: String,
}

#[derive(Debug, Clone)]
pub struct Pipeline {
    pub id: String,
}

/// A build as `GET /v1/builds/{id}` returns it.
#[derive(Debug, Clone)]
pub struct Build {
    pub id: String,
    pub status: String,
    /// The whole `build` object.
    pub json: Value,
}

impl Build {
    fn from_json(json: &Value) -> Self {
        Self {
            id: text(json, "id"),
            status: text(json, "status"),
            json: json.clone(),
        }
    }

    /// The build's steps in the order they ran, as `(name, status)`.
    pub fn steps(&self) -> Vec<(String, String)> {
        self.json["step_results"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|step| (text(step, "name"), text(step, "status")))
            .collect()
    }

    /// The status of the step called `name`, if the build ran it.
    pub fn step(&self, name: &str) -> Option<String> {
        self.steps()
            .into_iter()
            .find(|(step, _)| step == name)
            .map(|(_, status)| status)
    }
}

/// A file a build stored.
#[derive(Debug, Clone)]
pub struct Artifact {
    pub id: String,
    pub name: String,
    /// `apk`, `aab`, `ipa`, `app` or `generic`.
    pub kind: String,
    pub json: Value,
}

/// The string at `key`, or an empty one.
fn text(json: &Value, key: &str) -> String {
    json[key].as_str().unwrap_or_default().to_string()
}

impl Api {
    pub fn new(base: &str, token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            // The test process may sit behind a proxy; the daemon is local.
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .build()
            .expect("build the API client");
        Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            token,
        }
    }

    /// The session or API token this client sends, if it is signed in.
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    fn with_token(&self, token: &str) -> Self {
        Self {
            token: Some(token.to_string()),
            ..self.clone()
        }
    }

    /// One request. Returns the status and the body as JSON (`Null` when
    /// the body is not JSON).
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .http
            .request(method.clone(), format!("{}{path}", self.base));
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .unwrap_or_else(|error| panic!("{method} {path} did not reach the daemon: {error}"));
        let status = response.status();
        let bytes = response.bytes().await.unwrap_or_default();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn expect_ok(&self, method: Method, path: &str, body: Option<&Value>) -> Value {
        let (status, answer) = self.send(method.clone(), path, body).await;
        assert!(
            status.is_success(),
            "{method} {path} was refused with {status}: {answer}"
        );
        answer
    }

    pub async fn get(&self, path: &str) -> Value {
        self.expect_ok(Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Value {
        self.expect_ok(Method::POST, path, Some(&body)).await
    }

    pub async fn put(&self, path: &str, body: Value) -> Value {
        self.expect_ok(Method::PUT, path, Some(&body)).await
    }

    /// Whether the daemon has loaded its database and key.
    pub async fn is_ready(&self) -> bool {
        let request = self.http.get(format!("{}/readyz", self.base));
        request
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }

    /// `GET /v1/public/setup-status`, which needs no sign-in.
    pub async fn setup_status(&self) -> Value {
        self.get("/v1/public/setup-status").await
    }

    /// Trades the token of `oore setup token` for a setup session. The
    /// returned client carries it.
    pub async fn verify_setup_token(&self, token: &str) -> Self {
        let session = self
            .post(
                "/v1/setup/bootstrap-token/verify",
                json!({ "token": token }),
            )
            .await;
        self.with_token(&text(&session, "session_token"))
    }

    /// Setup: reach this Oore from its own machine only, without OIDC.
    pub async fn choose_local_only(&self) {
        self.post("/v1/setup/preferences", json!({ "runtime_mode": "local" }))
            .await;
    }

    /// Setup: name the owner of a Local Only Oore.
    pub async fn create_local_owner(&self, email: &str) {
        self.post("/v1/setup/local-owner/create", json!({ "email": email }))
            .await;
    }

    pub async fn complete_setup(&self) {
        self.post("/v1/setup/complete", json!({})).await;
    }

    /// `POST /v1/auth/local/login`: the passwordless sign-in a Local Only
    /// Oore allows from loopback. Without `email` it signs in the only user.
    /// The returned client carries the session.
    pub async fn local_login(&self, email: Option<&str>) -> Self {
        let body = match email {
            Some(email) => json!({ "email": email }),
            None => json!({}),
        };
        let session = self.post("/v1/auth/local/login", body).await;
        self.with_token(&text(&session, "session_token"))
    }

    /// Who this client is signed in as.
    pub async fn me(&self) -> Value {
        self.get("/v1/users/me").await
    }

    /// A new API token of the signed-in user, as a client that carries it.
    /// `abilities` are `read`, `build`, `release_manage` and so on.
    pub async fn create_api_token(&self, name: &str, abilities: &[&str]) -> Self {
        let created = self
            .post(
                "/v1/api-tokens",
                json!({ "name": name, "abilities": abilities }),
            )
            .await;
        let token = created["token"]
            .as_str()
            .unwrap_or_else(|| panic!("no token in the answer: {created}"));
        self.with_token(token)
    }

    /// The runner with this ID, if the daemon knows it.
    pub async fn runner(&self, id: &str) -> Option<Value> {
        let listed = self.get("/v1/runners").await;
        let runners = listed["runners"].as_array()?;
        runners.iter().find(|runner| runner["id"] == id).cloned()
    }

    /// Adds an app whose source is a git repository on this machine.
    pub async fn create_app(&self, name: &str, repository: &Path) -> App {
        let created = self
            .post(
                "/v1/projects",
                json!({
                    "name": name,
                    "local_repository_path": repository,
                    // The tests name their pipelines themselves.
                    "auto_add_pipelines": false,
                }),
            )
            .await;
        App {
            id: text(&created["project"], "id"),
        }
    }

    pub async fn app(&self, app: &App) -> Value {
        self.get(&format!("/v1/projects/{}", app.id)).await["project"].clone()
    }

    /// Adds a pipeline that builds what the file at `config_path` says.
    pub async fn create_pipeline(&self, app: &App, name: &str, config_path: &str) -> Pipeline {
        let created = self
            .post(
                &format!("/v1/projects/{}/pipelines", app.id),
                json!({ "name": name, "config_path": config_path }),
            )
            .await;
        Pipeline {
            id: text(&created["pipeline"], "id"),
        }
    }

    /// Stores a secret of the app, which its builds can name.
    pub async fn create_app_secret(&self, app: &App, name: &str, value: &str) {
        self.post(
            &format!("/v1/projects/{}/secrets", app.id),
            json!({ "name": name, "value": value }),
        )
        .await;
    }

    /// Connects the app to Google Play: stores the service account key as
    /// the app's secret `secret_name` and names the package it publishes.
    pub async fn connect_google_play(
        &self,
        app: &App,
        secret_name: &str,
        service_account_key: &str,
        package_name: &str,
    ) -> Value {
        self.create_app_secret(app, secret_name, service_account_key)
            .await;
        self.put(
            &format!("/v1/projects/{}/stores/google-play", app.id),
            json!({ "service_account_secret": secret_name, "package_name": package_name }),
        )
        .await
    }

    /// The app's store connections.
    pub async fn stores(&self, app: &App) -> Value {
        self.get(&format!("/v1/projects/{}/stores", app.id)).await
    }

    /// Queues a build of the pipeline at the head of the app's default
    /// branch, as "Run build" does.
    pub async fn start_build(&self, app: &App, pipeline: &Pipeline) -> Build {
        let created = self
            .post(
                &format!("/v1/projects/{}/builds", app.id),
                json!({ "pipeline_id": pipeline.id }),
            )
            .await;
        Build::from_json(&created["build"])
    }

    pub async fn build(&self, id: &str) -> Build {
        Build::from_json(&self.get(&format!("/v1/builds/{id}")).await["build"])
    }

    /// Waits until the build has ended, whichever way.
    pub async fn wait_for_build_to_end(&self, id: &str) -> Build {
        wait_for(&format!("build {id} to end"), || async {
            let build = self.build(id).await;
            FINAL_BUILD_STATUSES
                .contains(&build.status.as_str())
                .then_some(build)
        })
        .await
    }

    /// Waits until the build has ended and panics, with its log, unless it
    /// succeeded.
    pub async fn wait_for_build_to_succeed(&self, id: &str) -> Build {
        let build = self.wait_for_build_to_end(id).await;
        assert!(
            build.status == "succeeded",
            "build {id} ended as {} ({}), steps {:?}\n----- build log -----\n{}",
            build.status,
            build.json["error_message"],
            build.steps(),
            self.build_log(id).await.join("\n")
        );
        build
    }

    /// Every line of the build's log the daemon holds, in order.
    pub async fn build_log(&self, build_id: &str) -> Vec<String> {
        let mut lines = Vec::new();
        let mut after: i64 = -1;
        loop {
            let page = self
                .get(&format!(
                    "/v1/builds/{build_id}/logs?after_sequence={after}&limit={LOG_PAGE}"
                ))
                .await;
            let entries = page["logs"].as_array().cloned().unwrap_or_default();
            for entry in &entries {
                lines.push(text(entry, "content"));
                after = entry["sequence"].as_i64().unwrap_or(after);
            }
            if entries.len() < LOG_PAGE {
                return lines;
            }
        }
    }

    /// The files the build stored.
    pub async fn artifacts(&self, build_id: &str) -> Vec<Artifact> {
        let listed = self.get(&format!("/v1/builds/{build_id}/artifacts")).await;
        let artifacts = listed["artifacts"].as_array().cloned().unwrap_or_default();
        artifacts
            .iter()
            .map(|artifact| Artifact {
                id: text(artifact, "id"),
                name: text(artifact, "name"),
                kind: text(artifact, "artifact_type"),
                json: artifact.clone(),
            })
            .collect()
    }

    /// Downloads a stored file the way the web app does: ask for a link,
    /// then follow it.
    pub async fn download(&self, artifact: &Artifact) -> Vec<u8> {
        let link = self
            .post(
                &format!("/v1/artifacts/{}/download-link", artifact.id),
                json!({}),
            )
            .await;
        let url = text(&link, "download_url");
        // Local storage hands out a path on the daemon itself.
        let url = match url.strip_prefix('/') {
            Some(path) => format!("{}/{path}", self.base),
            None => url,
        };
        let response = self.http.get(&url).send().await.expect("follow the link");
        assert!(
            response.status().is_success(),
            "downloading {} was refused with {}",
            artifact.name,
            response.status()
        );
        response.bytes().await.expect("read the file").to_vec()
    }

    /// Sends a finished build's App Bundle to a Google Play track, as "Send
    /// to Google Play" does. Returns the new build that does the upload.
    pub async fn send_to_google_play(&self, build_id: &str, track: &str) -> Build {
        let sent = self
            .post(
                &format!("/v1/builds/{build_id}/send"),
                json!({ "store": "google_play", "track": track }),
            )
            .await;
        Build::from_json(&sent["build"])
    }

    /// The releases Oore recorded for a build.
    pub async fn releases_of_build(&self, build_id: &str) -> Vec<Value> {
        let listed = self.get(&format!("/v1/releases?build_id={build_id}")).await;
        listed["releases"].as_array().cloned().unwrap_or_default()
    }
}
