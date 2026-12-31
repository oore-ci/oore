//! An Oore connected to the GitHub stand-in the way the product connects:
//! the app-manifest flow, played by the test as the browser.
//!
//! GitHub sources need External Access or a container. The tests run the
//! daemon as it runs in a container (`OORE_CONTAINER=1`), which needs no
//! identity provider: setup hands the owner a single-use sign-in.

use std::path::PathBuf;
use std::time::Duration;

use oore_contract::service_urls::Service;
use oore_fakes::github::{App as GitHubApp, GitHub, Installed, Pushed, Repos, Webhook};
use reqwest::header::{COOKIE, LOCATION, SET_COOKIE};
use serde_json::{Value, json};

use crate::api::{Api, App, Build, Pipeline};
use crate::fixtures::{android_pipeline, app_bundle, copy_bundle_script};
use crate::harness::{Oore, wait_for};
use crate::source::{Mirror, Source};

pub const OWNER: &str = "owner@oore.invalid";
/// The address GitHub is told to send webhooks to. The test delivers them to
/// the daemon's loopback address itself.
pub const PUBLIC_URL: &str = "https://oore.example.test";
/// Where the web app sends the browser back to: one of the default origins.
const WEB_APP: &str = "http://localhost:3000/settings/integrations";
/// The account that registers the GitHub App.
pub const APP_OWNER: &str = "acme";

/// A daemon that reaches `github` instead of GitHub, set up and signed in.
pub async fn start(github: &GitHub, more_env: &[(&str, String)]) -> (Oore, Api) {
    let mut env = vec![
        (Service::GitHubApi.env(), github.served.url.clone()),
        ("OORE_CONTAINER", "1".to_string()),
    ];
    env.extend(more_env.iter().cloned());
    let oore = Oore::start_with(&env).await;
    let owner = set_up_in_a_container(&oore).await;
    (oore, owner)
}

/// Setup as the setup page does it in a container: the token from the
/// terminal, a local owner, and the sign-in that completing setup hands out.
async fn set_up_in_a_container(oore: &Oore) -> Api {
    let minted = oore
        .oore_cli("daemon", &["setup", "token", "--ttl", "15m", "--json"])
        .await;
    let token = minted["token"].as_str().expect("a setup token");
    let session = oore.api().verify_setup_token(token).await;
    session.choose_local_only().await;
    session.create_local_owner(OWNER).await;
    let completed = session.post("/v1/setup/complete", json!({})).await;
    let capability = completed["sign_in_capability"]
        .as_str()
        .unwrap_or_else(|| panic!("setup gave no sign-in: {completed}"));
    let signed_in = oore
        .api()
        .post(
            "/v1/auth/local/login",
            json!({ "email": OWNER, "recovery_capability": capability }),
        )
        .await;
    let session_token = signed_in["session_token"].as_str().expect("a session");
    Api::new(&oore.url, Some(session_token.to_string()))
}

/// A browser that follows no redirect by itself, so the test sees each one.
fn browser() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build the browser")
}

/// The text of `value="..."` of the form field called `name`, unescaped.
fn form_value(html: &str, name: &str) -> String {
    let field = format!("name=\"{name}\" value=\"");
    let start = html.find(&field).expect("the form has the field") + field.len();
    let end = html[start..].find('"').expect("the value ends") + start;
    html[start..end]
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// What the manifest flow left behind.
pub struct Connected {
    /// Oore's id of the integration.
    pub integration_id: String,
    /// The app as GitHub registered it.
    pub app: GitHubApp,
    /// The manifest Oore asked GitHub to register.
    pub manifest: Value,
    /// The address GitHub sent the browser back to, code and state included.
    pub callback_url: String,
    /// The cookie Oore set for the return from GitHub's install page.
    pub install_cookie: Option<String>,
    /// Where Oore sent the browser after the callback.
    pub install_page: String,
}

/// The browser's part of "Connect GitHub" up to Oore's answer to the
/// callback: Oore makes the manifest, the browser carries it to GitHub,
/// `wait` passes, and GitHub sends the browser back with a code.
async fn manifest_callback(
    oore: &Oore,
    owner: &Api,
    github: &GitHub,
    wait: Duration,
) -> (Value, String, reqwest::Response) {
    let started = owner
        .post(
            "/v1/integrations/github/start",
            json!({
                "webhook_url": format!("{PUBLIC_URL}/v1/webhooks/github"),
                "redirect_url": WEB_APP,
            }),
        )
        .await;
    let create_url = started["create_url"].as_str().expect("a create_url");
    // The public address is this daemon.
    let create_page = create_url.replace(PUBLIC_URL, &oore.url);
    let state = create_url
        .split_once("state=")
        .expect("the link carries the state")
        .1
        .to_string();
    let browser = browser();
    let page = browser
        .get(&create_page)
        .send()
        .await
        .expect("open the create page");
    assert!(page.status().is_success(), "{}", page.status());
    let html = page.text().await.expect("read the create page");
    assert!(
        html.contains("action=\"https://github.com/settings/apps/new?state="),
        "the page posts the manifest to GitHub: {html}"
    );
    let manifest: Value =
        serde_json::from_str(&form_value(&html, "manifest")).expect("the manifest is JSON");

    // GitHub shows the manifest, the person confirms, and GitHub redirects
    // to the manifest's redirect_url with a code.
    let code = "manifest-code-1";
    github.prepare_manifest_code(code, manifest.clone(), APP_OWNER);
    github.served.shared.clock.advance(wait);
    let callback = manifest["redirect_url"]
        .as_str()
        .expect("the manifest names the callback")
        .replace(PUBLIC_URL, &oore.url);
    let callback = format!("{callback}?code={code}&state={state}");
    let answer = browser
        .get(&callback)
        .send()
        .await
        .expect("open the callback");
    (manifest, callback, answer)
}

/// Opens `url` as a browser that follows no redirect. Returns the status and
/// the page.
pub async fn open(url: &str) -> (reqwest::StatusCode, String) {
    let answer = browser().get(url).send().await.expect("open the page");
    (answer.status(), answer.text().await.unwrap_or_default())
}

/// "Connect GitHub" by a person who confirms on GitHub only after `wait`.
/// Returns Oore's answer to the callback.
pub async fn register_app_after(
    oore: &Oore,
    owner: &Api,
    github: &GitHub,
    wait: Duration,
) -> (reqwest::StatusCode, String) {
    let (_, _, answer) = manifest_callback(oore, owner, github, wait).await;
    (answer.status(), answer.text().await.unwrap_or_default())
}

/// Registers Oore's GitHub App the way "Connect GitHub" does: Oore makes
/// the manifest, the browser carries it to GitHub, GitHub sends the browser
/// back with a code, and Oore trades the code for the app's credentials.
pub async fn register_app(oore: &Oore, owner: &Api, github: &GitHub) -> Connected {
    let (manifest, callback_url, answer) =
        manifest_callback(oore, owner, github, Duration::ZERO).await;
    assert!(
        answer.status().is_redirection(),
        "the callback failed: {} {}",
        answer.status(),
        answer.text().await.unwrap_or_default()
    );
    let install_page = answer.headers()[LOCATION]
        .to_str()
        .expect("a location")
        .to_string();
    let install_cookie = answer
        .headers()
        .get(SET_COOKIE)
        .and_then(|cookie| cookie.to_str().ok())
        .and_then(|cookie| cookie.split(';').next())
        .map(str::to_string);

    let listed = owner.get("/v1/integrations").await;
    let integrations = listed["integrations"].as_array().expect("integrations");
    assert_eq!(integrations.len(), 1, "{listed}");
    let slug = integrations[0]["app_slug"].as_str().expect("an app slug");
    Connected {
        integration_id: integrations[0]["id"].as_str().expect("an id").to_string(),
        app: github.app(slug).expect("GitHub registered the app"),
        manifest,
        callback_url,
        install_cookie,
        install_page,
    }
}

impl Connected {
    /// The account's owner installs the app on GitHub's install page, and
    /// GitHub sends the browser back to the manifest's `setup_url`, where
    /// Oore reads the installations and their repositories.
    pub async fn install(
        &self,
        oore: &Oore,
        github: &GitHub,
        account: &str,
        repos: Repos,
    ) -> Installed {
        let installed = github.install(self.app.id, account, repos);
        let setup_url = self.manifest["setup_url"]
            .as_str()
            .expect("the manifest names the setup page")
            .replace(PUBLIC_URL, &oore.url);
        let mut request = browser().get(format!(
            "{setup_url}?installation_id={}&setup_action=install",
            installed.id
        ));
        if let Some(cookie) = &self.install_cookie {
            request = request.header(COOKIE, cookie);
        }
        let page = request.send().await.expect("open the setup page");
        assert!(page.status().is_success(), "{}", page.status());
        installed
    }
}

/// Registers the app and installs it on [`APP_OWNER`] with every repository.
pub async fn connect(oore: &Oore, owner: &Api, github: &GitHub) -> (Connected, Installed) {
    let connected = register_app(oore, owner, github).await;
    let installed = connected.install(oore, github, APP_OWNER, Repos::All).await;
    (connected, installed)
}

/// What the web app does with GitHub sources, on top of the shared [`Api`].
pub trait GitHubSources {
    /// Asks Oore to read the installations and repositories again, as the
    /// "Sync" button does. Returns the status and the answer.
    async fn sync(&self, integration_id: &str) -> (reqwest::StatusCode, Value);
    async fn installations(&self, integration_id: &str) -> Vec<Value>;
    /// The repositories Oore knows of the integration, by full name.
    async fn repositories(&self, integration_id: &str) -> Vec<Value>;
    /// Oore's id of the repository, if it knows it.
    async fn repository_id(&self, integration_id: &str, full_name: &str) -> Option<String>;
    /// Adds an app whose source is the repository. Oore reads the default
    /// branch and adds a pipeline for each pipeline file it finds.
    async fn create_app_from_repository(&self, name: &str, repository_id: &str) -> App;
    async fn pipelines(&self, app: &App) -> Vec<Value>;
    /// The app's builds, oldest first.
    async fn builds_of(&self, app: &App) -> Vec<Build>;
}

impl GitHubSources for Api {
    async fn sync(&self, integration_id: &str) -> (reqwest::StatusCode, Value) {
        self.send(
            reqwest::Method::POST,
            &format!("/v1/integrations/{integration_id}/installations"),
            Some(&json!({})),
        )
        .await
    }

    async fn installations(&self, integration_id: &str) -> Vec<Value> {
        let listed = self
            .get(&format!("/v1/integrations/{integration_id}/installations"))
            .await;
        listed["installations"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    async fn repositories(&self, integration_id: &str) -> Vec<Value> {
        let listed = self
            .get(&format!(
                "/v1/integrations/{integration_id}/repositories?limit=100"
            ))
            .await;
        listed["repositories"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    async fn repository_id(&self, integration_id: &str, full_name: &str) -> Option<String> {
        let repositories = self.repositories(integration_id).await;
        let found = repositories
            .iter()
            .find(|repository| repository["full_name"] == full_name)?;
        found["id"].as_str().map(str::to_string)
    }

    async fn create_app_from_repository(&self, name: &str, repository_id: &str) -> App {
        let created = self
            .post(
                "/v1/projects",
                json!({ "name": name, "repository_id": repository_id }),
            )
            .await;
        App {
            id: created["project"]["id"]
                .as_str()
                .expect("the new app has an id")
                .to_string(),
        }
    }

    async fn pipelines(&self, app: &App) -> Vec<Value> {
        let listed = self
            .get(&format!("/v1/projects/{}/pipelines", app.id))
            .await;
        listed["pipelines"].as_array().cloned().unwrap_or_default()
    }

    async fn builds_of(&self, app: &App) -> Vec<Build> {
        let listed = self
            .get(&format!("/v1/builds?project_id={}&limit=100", app.id))
            .await;
        let mut builds = listed["builds"].as_array().cloned().unwrap_or_default();
        builds.sort_by_key(|build| build["build_number"].as_i64());
        let mut found = Vec::new();
        for build in builds {
            found.push(self.build(build["id"].as_str().expect("a build id")).await);
        }
        found
    }
}

/// Files a build script waits for, one per commit, so that a test decides
/// when the build of a commit goes on.
pub struct Gate {
    pub(crate) path: PathBuf,
}

impl Gate {
    /// The shell lines that wait until the gate is open for the commit that
    /// is checked out.
    pub fn wait_script(&self) -> String {
        format!(
            "while [ ! -e \"{}.$(git rev-parse HEAD)\" ]; do sleep 0.05; done",
            self.path.display()
        )
    }

    /// Lets the build of the commit go on.
    pub fn open(&self, sha: &str) {
        let file = format!("{}.{sha}", self.path.display());
        std::fs::write(file, b"").expect("open the gate");
    }
}

/// The pipeline file of the demo app: an Android build that runs `script`
/// and stores the App Bundle, started by what `on` says (the YAML of the
/// file's `on`, or empty for the pipeline's own trigger settings).
pub fn pipeline_file(script: &str, on: &str) -> String {
    let mut yaml = android_pipeline(script, "build/app/outputs/bundle/release/*.aab", "");
    if !on.is_empty() {
        yaml.push_str("on:\n");
        for line in on.lines() {
            yaml.push_str(&format!("  {line}\n"));
        }
    }
    yaml
}

/// The repository every demo uses.
pub const REPO: &str = "acme/app";
const PACKAGE: &str = "build.oore.wholerelease";

/// An Oore connected to GitHub with one app, built from [`REPO`].
pub struct Demo<'a> {
    pub github: &'a GitHub,
    pub oore: Oore,
    pub owner: Api,
    pub connected: Connected,
    pub installed: Installed,
    pub repo: Source<'a>,
    pub app: App,
    pub pipeline: Pipeline,
    /// The build script waits for this when [`Demo::start_gated`] made it.
    pub gate: Gate,
}

impl<'a> Demo<'a> {
    /// A demo whose build copies the committed App Bundle.
    pub async fn start(github: &'a GitHub, mirror: &'a Mirror, on: &str) -> Self {
        Self::start_with_script(github, mirror, &copy_bundle_script(), on).await
    }

    /// A demo whose build waits for [`Demo::gate`] first.
    pub async fn start_gated(github: &'a GitHub, mirror: &'a Mirror, on: &str) -> Self {
        let gate = mirror.gate();
        let script = format!("{}\n{}", gate.wait_script(), copy_bundle_script());
        Self::start_inner(github, mirror, &pipeline_file(&script, on), gate).await
    }

    /// A demo whose build runs `script`. The first commit is on GitHub
    /// before Oore connects, so it starts no build.
    pub async fn start_with_script(
        github: &'a GitHub,
        mirror: &'a Mirror,
        script: &str,
        on: &str,
    ) -> Self {
        Self::start_with_file(github, mirror, &pipeline_file(script, on)).await
    }

    /// A demo whose `.oore.yaml` is `pipeline_file`.
    pub async fn start_with_file(
        github: &'a GitHub,
        mirror: &'a Mirror,
        pipeline_file: &str,
    ) -> Self {
        Self::start_inner(github, mirror, pipeline_file, mirror.gate()).await
    }

    async fn start_inner(
        github: &'a GitHub,
        mirror: &'a Mirror,
        pipeline_file: &str,
        gate: Gate,
    ) -> Self {
        let repo = mirror.create_repo(github, REPO, true);
        repo.push(
            "main",
            "first commit",
            &[
                (".oore.yaml", pipeline_file.as_bytes()),
                ("fixtures/app-release.aab", &app_bundle(PACKAGE, 1, "1.0.0")),
            ],
        );
        let (oore, owner) = start(github, &[mirror.env()]).await;
        let (connected, installed) = connect(&oore, &owner, github).await;
        let repository_id = owner
            .repository_id(&connected.integration_id, REPO)
            .await
            .expect("Oore knows the repository");
        let app = owner
            .create_app_from_repository("Demo", &repository_id)
            .await;
        // Oore reads the repository for pipeline files after it answered.
        let pipeline = wait_for("the pipeline of .oore.yaml", || async {
            let pipelines = owner.pipelines(&app).await;
            let id = pipelines.first()?["id"].as_str()?.to_string();
            Some(Pipeline { id })
        })
        .await;
        Self {
            github,
            oore,
            owner,
            connected,
            installed,
            repo,
            app,
            pipeline,
            gate,
        }
    }

    pub async fn start_runner(&self) {
        self.oore.start_runner(&self.owner, "builder-1").await;
    }

    /// Where GitHub sends this Oore's webhooks.
    pub fn webhook_url(&self) -> String {
        format!("{}/v1/webhooks/github", self.oore.url)
    }

    /// Delivers the webhooks as GitHub does, signed with the app's secret.
    pub async fn deliver(&self, webhooks: &[Webhook]) {
        for webhook in webhooks {
            let answer = self
                .github
                .deliver(&self.webhook_url(), webhook)
                .await
                .expect("reach the daemon");
            assert!(
                answer.status().is_success(),
                "Oore refused a {} webhook: {}",
                webhook.event,
                answer.status()
            );
        }
    }

    /// Pushes a commit and delivers GitHub's webhooks for it.
    pub async fn push(&self, branch: &str, message: &str, files: &[(&str, &[u8])]) -> Pushed {
        let pushed = self.repo.push(branch, message, files);
        self.deliver(&pushed.webhooks).await;
        pushed
    }

    pub async fn builds(&self) -> Vec<Build> {
        self.owner.builds_of(&self.app).await
    }

    /// Waits until the app has a build of `sha`, and returns it.
    pub async fn wait_for_build_of(&self, sha: &str) -> Build {
        wait_for(&format!("a build of {sha}"), || async {
            let builds = self.builds().await;
            builds
                .into_iter()
                .find(|build| build.json["commit_sha"] == sha)
        })
        .await
    }

    /// Waits until Oore has worked through every webhook delivered so far.
    /// Oore takes a repository's webhooks in order, so it pushes one more
    /// commit to `main`, which must build, and waits for that build. Returns
    /// that commit.
    pub async fn wait_until_webhooks_are_processed(&self) -> String {
        let marker = self.push("main", "marker", &[("MARKER", b"1")]).await;
        self.wait_for_build_of(&marker.sha).await;
        marker.sha
    }

    /// The commit's check runs at GitHub, oldest first.
    pub fn check_runs(&self, sha: &str) -> Vec<Value> {
        self.github.check_runs(REPO, sha)
    }

    /// Waits until the commit has one check run that `matches`.
    pub async fn wait_for_check(&self, sha: &str, matches: impl Fn(&Value) -> bool) -> Value {
        wait_for(&format!("the check run of {sha}"), || async {
            let runs = self.check_runs(sha);
            assert!(runs.len() <= 1, "more than one check run: {runs:#?}");
            runs.into_iter().find(|run| matches(run))
        })
        .await
    }

    /// Waits until the commit's one check run is completed with `conclusion`.
    pub async fn wait_for_conclusion(&self, sha: &str, conclusion: &str) -> Value {
        self.wait_for_check(sha, |run| {
            run["status"] == "completed" && run["conclusion"] == conclusion
        })
        .await
    }

    /// Waits until Oore has nothing left to report about a build. GitHub shows
    /// a check a moment before Oore has noted that it is there.
    pub async fn wait_until_done_reporting(&self, build_id: &str) {
        let database = self.oore.data_dir().join("oore.db");
        let database = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display()))
            .await
            .unwrap();
        wait_for("Oore to finish reporting the build", || async {
            sqlx::query_scalar::<_, bool>(
                "SELECT scm_reported_status IS status FROM builds WHERE id = ?1",
            )
            .bind(build_id)
            .fetch_one(&database)
            .await
            .unwrap()
            .then_some(())
        })
        .await;
    }
}
