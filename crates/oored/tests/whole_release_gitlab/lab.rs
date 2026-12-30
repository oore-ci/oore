//! What every GitLab test starts from: a GitLab stand-in, an Oore that may
//! connect to it, and the calls the web app makes around a GitLab source.

use std::path::PathBuf;

use oore_fakes::gitlab::{Commit, Delivered, Event, GitLab, Hook, Namespace, Status};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::api::{Api, App};
use crate::fixtures::android_pipeline;
use crate::harness::{Oore, wait_for};

/// Where the web app of these tests lives. Links in commit statuses point
/// there.
pub const WEB: &str = "https://oore.example.test";

/// The name Oore gives the commit status of the one pipeline these tests
/// have: the pipeline's name and its platform.
pub const STATUS_NAME: &str = "Oore: Default (Android)";

/// The address of GitLab's API for setting a commit status, for a
/// [`oore_fakes::Fault`] or a look at what Oore asked.
pub const STATUS_POSTS: &str = "/api/v4/projects/*/statuses/*";

/// A GitLab source of Oore.
#[derive(Debug, Clone)]
pub struct Source {
    pub id: String,
}

/// The calls around a GitLab source, as the web app makes them.
pub trait GitLabCalls {
    /// `POST /v1/integrations/gitlab/start` with an access token. Returns
    /// the answer whatever it is.
    async fn try_connect_token(&self, host: &str, token: &str) -> (StatusCode, Value);
    /// Connects with an access token. Panics if Oore refuses.
    async fn connect_token(&self, host: &str, token: &str) -> Source;
    /// The source as `GET /v1/integrations/{id}` gives it.
    async fn source(&self, source: &Source) -> Value;
    /// Every repository Oore lists for the source.
    async fn repositories(&self, source: &Source) -> Vec<Value>;
    /// The listed repository called `full_name`. Panics if there is none.
    async fn repository(&self, source: &Source, full_name: &str) -> Value;
    /// "Sync": asks GitLab for the projects again.
    async fn sync(&self, source: &Source) -> (StatusCode, Value);
    /// Adds an app that builds from a listed repository.
    async fn create_app_from(&self, name: &str, repository_id: &str) -> App;
    async fn pipelines(&self, app: &App) -> Vec<Value>;
    /// The app's builds, newest first.
    async fn builds(&self, app: &App) -> Vec<Value>;
    /// Makes a webhook secret for the repository and returns it.
    async fn webhook_secret(&self, repository_id: &str) -> String;
    /// The open problems with sources that Oore shows an operator. A
    /// runner on a full disk is a problem of the machine the tests run on.
    async fn incidents(&self) -> Vec<Value>;
}

fn list(answer: &Value, key: &str) -> Vec<Value> {
    answer[key].as_array().cloned().unwrap_or_default()
}

impl GitLabCalls for Api {
    async fn try_connect_token(&self, host: &str, token: &str) -> (StatusCode, Value) {
        let body =
            json!({ "host_url": host, "auth_mode": "personal_token", "access_token": token });
        self.send(Method::POST, "/v1/integrations/gitlab/start", Some(&body))
            .await
    }

    async fn connect_token(&self, host: &str, token: &str) -> Source {
        let (status, answer) = self.try_connect_token(host, token).await;
        assert_eq!(status, 200, "connecting GitLab was refused: {answer}");
        assert_eq!(answer["integration"]["status"], "active", "{answer}");
        Source {
            id: answer["integration"]["id"]
                .as_str()
                .expect("the source's ID")
                .to_string(),
        }
    }

    async fn source(&self, source: &Source) -> Value {
        self.get(&format!("/v1/integrations/{}", source.id)).await["integration"].clone()
    }

    async fn repositories(&self, source: &Source) -> Vec<Value> {
        let mut all = Vec::new();
        loop {
            let page = self
                .get(&format!(
                    "/v1/integrations/{}/repositories?limit=100&offset={}",
                    source.id,
                    all.len()
                ))
                .await;
            let repositories = list(&page, "repositories");
            let total = page["total"].as_u64().unwrap_or_default() as usize;
            let was_empty = repositories.is_empty();
            all.extend(repositories);
            if was_empty || all.len() >= total {
                return all;
            }
        }
    }

    async fn repository(&self, source: &Source, full_name: &str) -> Value {
        let repositories = self.repositories(source).await;
        repositories
            .iter()
            .find(|repository| repository["full_name"] == full_name)
            .cloned()
            .unwrap_or_else(|| panic!("Oore lists no {full_name}: {repositories:?}"))
    }

    async fn sync(&self, source: &Source) -> (StatusCode, Value) {
        let path = format!("/v1/integrations/{}/installations", source.id);
        self.send(Method::POST, &path, Some(&json!({}))).await
    }

    async fn create_app_from(&self, name: &str, repository_id: &str) -> App {
        let created = self
            .post(
                "/v1/projects",
                json!({ "name": name, "repository_id": repository_id }),
            )
            .await;
        App {
            id: created["project"]["id"]
                .as_str()
                .expect("the app's ID")
                .to_string(),
        }
    }

    async fn pipelines(&self, app: &App) -> Vec<Value> {
        let listed = self
            .get(&format!("/v1/projects/{}/pipelines", app.id))
            .await;
        list(&listed, "pipelines")
    }

    async fn builds(&self, app: &App) -> Vec<Value> {
        let listed = self.get(&format!("/v1/builds?project_id={}", app.id)).await;
        list(&listed, "builds")
    }

    async fn webhook_secret(&self, repository_id: &str) -> String {
        let made = self
            .post(
                &format!("/v1/integration-repositories/{repository_id}/gitlab-webhook-secret"),
                json!({}),
            )
            .await;
        made["webhook_secret"]
            .as_str()
            .expect("the webhook secret")
            .to_string()
    }

    async fn incidents(&self) -> Vec<Value> {
        let mut all = list(&self.get("/v1/operator-incidents").await, "incidents");
        all.retain(|incident| incident["resource_kind"] == "source");
        all
    }
}

/// An Oore that may connect to GitLab, with its owner signed in.
///
/// GitHub and GitLab are for an Oore that others reach, or one in a
/// container. The tests take the container: it needs no identity provider.
/// The owner signs in with the link the setup hands out there.
pub async fn start_oore() -> (Oore, Api) {
    let oore = Oore::start_with(&[("OORE_CONTAINER", "1".to_string())]).await;
    let minted = oore
        .oore_cli("daemon", &["setup", "token", "--ttl", "15m", "--json"])
        .await;
    let token = minted["token"].as_str().expect("a setup token");
    let setup = oore.api().verify_setup_token(token).await;
    setup.choose_local_only().await;
    setup.create_local_owner("owner@example.test").await;
    let done = setup.post("/v1/setup/complete", json!({})).await;
    let signed_in = oore
        .api()
        .post(
            "/v1/auth/local/login",
            json!({ "recovery_capability": done["sign_in_capability"] }),
        )
        .await;
    let session = signed_in["session_token"].as_str().expect("a session");
    let owner = Api::new(&oore.url, Some(session.to_string()));
    // Where the web app is, so that commit statuses can link to a build.
    owner
        .put(
            "/v1/settings/external-access/network",
            json!({ "allowed_origins": [WEB] }),
        )
        .await;
    (oore, owner)
}

/// A GitLab project that is an app of Oore: connected with a token of
/// `ada`, who owns it, with one pipeline read from its `.oore.yaml` and a
/// webhook that reaches Oore.
pub struct Linked {
    pub gitlab: GitLab,
    pub oore: Oore,
    pub owner: Api,
    pub source: Source,
    /// Ada's token, which Oore holds.
    pub token: String,
    pub ada: u64,
    /// The GitLab project `ada/app`.
    pub project: u64,
    /// Oore's ID of the repository.
    pub repository_id: String,
    pub app: App,
    pub pipeline_id: String,
    /// The first commit, which holds the pipeline file.
    pub first: String,
    pub hook_url: String,
    pub hook_secret: String,
}

/// The pipeline file of [`Linked`]: a build that waits for [`Linked::gate`]
/// when `gated`, then writes one artifact.
pub fn pipeline_file(gate: Option<&PathBuf>) -> String {
    let mut script = String::new();
    if let Some(gate) = gate {
        script.push_str(&format!(
            "while [ ! -f '{}' ]; do sleep 0.05; done\n",
            gate.display()
        ));
    }
    script.push_str("mkdir -p out\nprintf 'built from GitLab' > out/app.txt");
    android_pipeline(&script, "out/*.txt", "")
}

impl Linked {
    /// See [`Linked`]. The build does not wait for the gate.
    pub async fn start() -> Self {
        Self::start_with(false, &["api"]).await
    }

    /// See [`Linked`]. With `gated`, a build runs until [`Linked::open_gate`].
    /// Ada's token has `scopes`.
    pub async fn start_with(gated: bool, scopes: &[&str]) -> Self {
        Self::start_on(GitLab::start().await, gated, scopes, None).await
    }

    /// [`Linked::start_with`] on a GitLab the test prepared, with a token
    /// that expires on `expires_on` (a day like `2027-01-31`).
    pub async fn start_on(
        gitlab: GitLab,
        gated: bool,
        scopes: &[&str],
        expires_on: Option<&str>,
    ) -> Self {
        let (oore, owner) = start_oore().await;
        let ada = gitlab.user("ada");
        let project = gitlab.project(Namespace::User(ada), "app");
        let gate = oore.root().join("gate");
        let file = pipeline_file(gated.then_some(&gate));
        let first = gitlab
            .push(
                project,
                "main",
                Commit::new("Add the pipeline").put(".oore.yaml", file),
            )
            .sha;
        let token = gitlab.personal_token(ada, scopes, expires_on);
        let source = owner.connect_token(gitlab.url(), &token).await;
        Self::link(gitlab, oore, owner, source, token, ada, project, first).await
    }

    /// Makes an app of `ada/app` of a connected source, and its webhook.
    #[allow(clippy::too_many_arguments)]
    pub async fn link(
        gitlab: GitLab,
        oore: Oore,
        owner: Api,
        source: Source,
        token: String,
        ada: u64,
        project: u64,
        first: String,
    ) -> Self {
        let repository = owner.repository(&source, "ada/app").await;
        let repository_id = repository["id"].as_str().expect("an ID").to_string();
        let app = owner.create_app_from("Demo", &repository_id).await;
        // Oore reads the default branch in the background and adds a
        // pipeline for the file it finds.
        let pipeline_id = wait_for("the pipeline of .oore.yaml", || async {
            let pipelines = owner.pipelines(&app).await;
            pipelines
                .first()
                .and_then(|pipeline| pipeline["id"].as_str().map(str::to_string))
        })
        .await;
        // A build is queued for the kind of machine Oore has runners of,
        // and waits for a Mac while it has none. So the tests that queue a
        // build before they start a runner register one first, which never
        // starts.
        let session = owner.token().expect("the owner is signed in");
        oore.oore_cli(
            "runner-idle",
            &[
                "runner",
                "register",
                "--daemon-url",
                &oore.url,
                "--token",
                session,
                "--name",
                "idle",
            ],
        )
        .await;
        let hook_secret = owner.webhook_secret(&repository_id).await;
        let hook_url = format!("{}/v1/webhooks/gitlab", oore.url);
        gitlab.add_hook(project, Hook::for_ci(&hook_url, &hook_secret));
        Self {
            gitlab,
            oore,
            owner,
            source,
            token,
            ada,
            project,
            repository_id,
            app,
            pipeline_id,
            first,
            hook_url,
            hook_secret,
        }
    }

    /// Lets gated builds go on.
    pub fn open_gate(&self) {
        std::fs::write(self.oore.root().join("gate"), b"").expect("open the gate");
    }

    /// Pushes a commit that changes `README.md` to `branch`. Returns the
    /// commit and the push event.
    pub fn push(&self, branch: &str, message: &str) -> (String, Event) {
        let commit = Commit::new(message).put("README.md", message);
        let pushed = self.gitlab.push(self.project, branch, commit);
        (pushed.sha, pushed.events[0].clone())
    }

    /// Sends the event through the project's webhook. Panics unless Oore
    /// took it.
    pub async fn deliver(&self, event: &Event) -> Value {
        let delivered = self.gitlab.deliver(event).await;
        assert_eq!(delivered.len(), 1, "one webhook wants the event");
        accepted(&delivered[0])
    }

    /// The build of `sha` once Oore has made it.
    pub async fn wait_for_build_of(&self, sha: &str) -> Value {
        wait_for(&format!("a build of {sha}"), || async {
            let builds = self.owner.builds(&self.app).await;
            builds.into_iter().find(|build| build["commit_sha"] == sha)
        })
        .await
    }

    /// The statuses GitLab shows for the commit.
    pub fn shown(&self, sha: &str) -> Vec<Status> {
        self.gitlab.latest_statuses(self.project, sha)
    }

    /// Waits until GitLab shows Oore's status of the commit in `state`.
    pub async fn wait_for_status(&self, sha: &str, state: &str) -> Status {
        wait_for(
            &format!("the status {state} of {sha} on GitLab"),
            || async {
                self.shown(sha)
                    .into_iter()
                    .find(|status| status.name == STATUS_NAME && status.state == state)
            },
        )
        .await
    }

    /// What GitLab answered each commit status Oore posted, oldest first.
    /// `0` is an answer that was lost on the way.
    pub fn status_posts(&self) -> Vec<u16> {
        let requests = &self.gitlab.served.shared.requests;
        let posts = requests.matching("POST", STATUS_POSTS);
        posts.iter().map(|asked| asked.status).collect()
    }

    /// Starts a runner, pushes a commit to `main`, delivers the push and
    /// waits for the build to end. Returns the commit and the build.
    pub async fn build_a_push(&self, message: &str) -> (String, crate::api::Build) {
        if self.owner.get("/v1/runners").await["runners"]
            .as_array()
            .is_none_or(|runners| !runners.iter().any(|r| r["status"] == "online"))
        {
            self.oore.start_runner(&self.owner, "builder-1").await;
        }
        let (sha, push) = self.push("main", message);
        self.deliver(&push).await;
        let build = self.wait_for_build_of(&sha).await;
        let build_id = build["id"].as_str().expect("the build's ID");
        (sha, self.owner.wait_for_build_to_end(build_id).await)
    }
}

/// What Oore answered a delivery it took.
pub fn accepted(delivered: &Delivered) -> Value {
    assert_eq!(
        delivered.status, 200,
        "Oore refused the webhook: {}",
        delivered.body
    );
    serde_json::from_str(&delivered.body).expect("Oore answers a webhook with JSON")
}
