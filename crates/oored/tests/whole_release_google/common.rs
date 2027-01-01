//! What the tests of this target share: an Oore whose daemon and runner
//! reach the Google stand-in, an app that publishes to Google Play, and the
//! API calls the shared `Api` has no helper for.

use oore_contract::service_urls::Service;
use oore_fakes::google::Google;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::api::{Api, App, Build, Pipeline};
use crate::fixtures::{Repo, android_pipeline, app_bundle, copy_bundle_script};
use crate::harness::Oore;

pub const PACKAGE: &str = "build.oore.wholerelease";
pub const VERSION_CODE: i64 = 42;
pub const SERVICE_ACCOUNT: &str = "publisher@whole-release.iam.gserviceaccount.com";
pub const KEY_SECRET: &str = "PLAY_SERVICE_ACCOUNT";

/// A test's Oore with an app connected to Google Play.
pub struct Setup {
    /// Keeps the daemon and the runner alive.
    pub oore: Oore,
    pub owner: Api,
    pub app: App,
    pub pipeline: Pipeline,
    /// The app's repository.
    pub repo: Repo,
}

/// An Oore that reaches `google` instead of Google, signed in as its owner.
pub async fn oore_at(google: &Google) -> (Oore, Api) {
    let oore = Oore::start_with(&[(Service::GoogleApis.env(), google.served.url.clone())]).await;
    let owner = oore.sign_in_owner().await;
    (oore, owner)
}

/// The app exists at Google Play and in Play's reporting, and the service
/// account may release it and read its vitals: what a person sets up in
/// Play Console before Oore can publish.
pub fn google_knows_the_app(google: &Google) {
    google.play.add_app(PACKAGE);
    google.play.grant(SERVICE_ACCOUNT, PACKAGE);
    google.reporting.add_app(PACKAGE);
    google.reporting.grant(SERVICE_ACCOUNT, PACKAGE);
}

/// An Oore with a runner and an app whose pipeline "builds" an App Bundle (a
/// copy of a committed one) and publishes it as `play` says: the YAML of
/// `publish.play` without the service account, such as `track: production,
/// rollout: 0.1`.
pub async fn oore_with_a_release_pipeline(google: &Google, play: &str) -> Setup {
    let setup = oore_with_a_pipeline_and_no_runner(google, play).await;
    setup.oore.start_runner(&setup.owner, "builder-1").await;
    setup
}

/// The `.oore.yaml` of that pipeline.
pub fn release_pipeline(play: &str) -> String {
    let publish = format!("{{ play: {{ {play}, service_account: {KEY_SECRET} }} }}");
    android_pipeline(
        &copy_bundle_script(),
        "build/app/outputs/bundle/release/*.aab",
        &publish,
    )
}

/// The same without a runner, for tests that build nothing: the app is
/// connected to Google Play and its pipeline is set up to publish.
pub async fn oore_with_a_pipeline_and_no_runner(google: &Google, play: &str) -> Setup {
    let (oore, owner) = oore_at(google).await;
    let pipeline_file = release_pipeline(play);
    let repo = Repo::create(
        oore.new_dir("repo"),
        &[
            (".oore.yaml", pipeline_file.as_bytes()),
            (
                "fixtures/app-release.aab",
                &app_bundle(PACKAGE, VERSION_CODE as u32, "1.0.0"),
            ),
        ],
    );
    let app = owner.create_app("Demo", &repo.path).await;
    owner
        .connect_google_play(
            &app,
            KEY_SECRET,
            &google.service_account(SERVICE_ACCOUNT),
            PACKAGE,
        )
        .await;
    let pipeline = owner.create_pipeline(&app, "release", ".oore.yaml").await;
    Setup {
        oore,
        owner,
        app,
        pipeline,
        repo,
    }
}

impl Setup {
    /// Runs the pipeline to its end and returns the build and the one
    /// release Oore recorded for it.
    pub async fn release(&self) -> (Build, Value) {
        let queued = self.owner.start_build(&self.app, &self.pipeline).await;
        let build = self.owner.wait_for_build_to_succeed(&queued.id).await;
        let releases = self.owner.releases_of_build(&build.id).await;
        assert_eq!(releases.len(), 1, "{releases:?}");
        (build, releases[0].clone())
    }
}

/// The calls of Oore's API these tests make and the shared `Api` has no
/// helper for.
pub trait GoogleApi {
    /// `GET /v1/releases/{id}`.
    async fn release(&self, id: &str) -> Value;
    /// `POST /v1/releases/{id}/{action}`, as the buttons of a release do.
    /// Returns the status and the answer, refusals included.
    async fn act(&self, release_id: &str, action: &str, body: Value) -> (StatusCode, Value);
    /// The same, for an action that must work. Returns the release.
    async fn act_ok(&self, release_id: &str, action: &str, body: Value) -> Value;
    /// The states a release went through, oldest first, as `(state, reason)`.
    async fn history(&self, release_id: &str) -> Vec<(String, String)>;
}

impl GoogleApi for Api {
    async fn release(&self, id: &str) -> Value {
        let answer = self.get(&format!("/v1/releases/{id}")).await;
        match answer.get("release") {
            Some(release) => release.clone(),
            None => answer,
        }
    }

    async fn act(&self, release_id: &str, action: &str, body: Value) -> (StatusCode, Value) {
        self.send(
            Method::POST,
            &format!("/v1/releases/{release_id}/{action}"),
            Some(&body),
        )
        .await
    }

    async fn act_ok(&self, release_id: &str, action: &str, body: Value) -> Value {
        let (status, answer) = self.act(release_id, action, body).await;
        assert!(
            status.is_success(),
            "{action} was refused with {status}: {answer}"
        );
        answer
    }

    async fn history(&self, release_id: &str) -> Vec<(String, String)> {
        let answer = self.get(&format!("/v1/releases/{release_id}")).await;
        answer["history"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                (
                    entry["to_state"].as_str().unwrap_or_default().to_string(),
                    entry["reason"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }
}

/// An empty JSON body.
pub fn nothing() -> Value {
    json!({})
}
